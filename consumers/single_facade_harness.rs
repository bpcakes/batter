use batter::runledger::native::test_support::create_ephemeral_database;
use std::{path::PathBuf, process::Command};

mod single_facade_harness_completion;

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> Outcome {
    let consumer = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("usage: single-facade-harness <consumer-binary>")?;
    let database = create_ephemeral_database("facade_consumer").await?;
    let status = Command::new(&consumer)
        .env("DATABASE_URL", database.url())
        .env("FACADE_CONSUMER_SUBJECT", database.name())
        .status();
    let teardown = database.teardown().await;
    single_facade_harness_completion::finish(status, teardown)?;
    println!("single-facade harness: disposable database created, consumed and dropped");
    Ok(())
}
