use der::asn1::{Ia5StringRef, OctetStringRef};
use der::{Decode, Sequence};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Im4pError {
    #[error("ASN.1 DER error decoding IM4P container: {0}")]
    Der(#[from] der::Error),
    #[error("not an IM4P container (expected IA5String 'IM4P', got '{0}')")]
    InvalidMagic(String),
}

#[derive(Sequence)]
struct RawIm4p<'a> {
    magic: Ia5StringRef<'a>,
    fourcc: Ia5StringRef<'a>,
    description: Ia5StringRef<'a>,
    payload: OctetStringRef<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Im4pContainer<'a> {
    pub fourcc: String,
    pub description: String,
    pub payload: &'a [u8],
}

/// Parses an Apple ASN.1 DER Image4 Payload (`IM4P`) container using RustCrypto's `der` crate.
/// Equivalent to Orchard's `im4p-payload@1` step for `D221_Multitouch.im4p`, `aopfw-iphone10baop.im4p`,
/// and `DeviceTree.d221ap.im4p`.
pub fn parse_im4p(data: &[u8]) -> Result<Im4pContainer<'_>, Im4pError> {
    let raw = RawIm4p::from_der(data)?;
    if raw.magic.as_str() != "IM4P" {
        return Err(Im4pError::InvalidMagic(raw.magic.as_str().to_string()));
    }
    Ok(Im4pContainer {
        fourcc: raw.fourcc.as_str().to_string(),
        description: raw.description.as_str().to_string(),
        payload: raw.payload.as_bytes(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use der::Encode;

    #[test]
    fn unwraps_valid_im4p_payload() {
        let sample = RawIm4p {
            magic: Ia5StringRef::new("IM4P").unwrap(),
            fourcc: Ia5StringRef::new("mtfw").unwrap(),
            description: Ia5StringRef::new("D221_Multitouch").unwrap(),
            payload: OctetStringRef::new(b"RAW_MTFW_PAYLOAD").unwrap(),
        };
        let encoded = sample.to_der().unwrap();

        let parsed = parse_im4p(&encoded).unwrap();
        assert_eq!(parsed.fourcc, "mtfw");
        assert_eq!(parsed.description, "D221_Multitouch");
        assert_eq!(parsed.payload, b"RAW_MTFW_PAYLOAD");
    }
}
