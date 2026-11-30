pub mod ekaci {
    pub mod builder {
        pub mod v1 {
            // tonic-generated code returns `Result<_, tonic::Status>`; we can't change it.
            #![allow(clippy::result_large_err)]
            tonic::include_proto!("ekaci.builder.v1");
        }
    }
}

pub use ekaci::builder::v1::*;
