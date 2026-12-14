#[path = "integration/discovery.rs"]
mod discovery;
#[path = "integration/load.rs"]
mod load;
#[path = "integration/parse.rs"]
mod parse;
#[cfg(unix)]
#[path = "integration/remote_discovery.rs"]
mod remote_discovery;
