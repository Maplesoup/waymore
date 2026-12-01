//! Types generated from `schema/*.proto` (prost). Private: the rest of the
//! workspace uses the idiomatic types in the parent modules.

#![allow(clippy::all, clippy::pedantic, missing_docs)]

pub mod common {
    pub mod v0 {
        include!(concat!(env!("OUT_DIR"), "/common.v0.rs"));
    }
}

pub mod ap {
    pub mod v0 {
        include!(concat!(env!("OUT_DIR"), "/ap.v0.rs"));
    }
}

pub mod vp {
    pub mod v0 {
        include!(concat!(env!("OUT_DIR"), "/vp.v0.rs"));
    }
}
