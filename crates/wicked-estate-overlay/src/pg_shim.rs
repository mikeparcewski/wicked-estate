//! TEMPORARY stand-in for lane F1's store-crate API (shared_pool, rt_block, PgSchema), so the PG
//! xedge can be built and live-tested before F1 merges. Deleted when PR2 rebases onto F1.
use wicked_estate_core::{Error, Result};

fn global_rt() -> &'static tokio::runtime::Runtime {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    })
}

pub fn rt_block<F: std::future::Future<Output = T>, T>(f: F) -> T {
    use tokio::runtime::RuntimeFlavor;
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| global_rt().block_on(f))
        }
        _ => global_rt().block_on(f),
    }
}

pub fn shared_pool(url: &str) -> Result<sqlx::PgPool> {
    rt_block(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .connect(url),
    )
    .map_err(|e| Error::Storage(e.to_string()))
}

pub struct PgSchema(String);
impl PgSchema {
    pub fn parse(name: &str) -> Result<Self> {
        Ok(Self(name.to_string()))
    }
    pub fn name(&self) -> &str {
        &self.0
    }
    pub fn quoted(&self) -> String {
        format!("\"{}\"", self.0)
    }
}
