//! Boot files for the Orchard/m1n1 path. Booting the phone itself (DFU,
//! PongoOS, m1n1, the RAM recovery) is the `orchard` command's job; `loi`
//! calls it rather than reimplementing it.

pub mod ramdisk;
