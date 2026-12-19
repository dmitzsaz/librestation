//! Stand-in for `tcng.rs` in builds without the `tcng-direct` feature (the station build): llmd
//! has no direct tidal-connect-ng controller there, music goes through mediad. A config with
//! `tcng_socket` is refused at start.

use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone)]
pub struct Tcng(());

impl Tcng {
    pub fn spawn(_path: PathBuf, _duck: Option<f32>) -> Tcng {
        eprintln!(
            "llmd: built without the tcng-direct feature: remove tcng_socket from the config"
        );
        std::process::exit(2)
    }
    pub fn focus(&self, _on: bool) {}
    pub fn answered(&self) {}
    pub fn sync(&self, _timeout: Duration) {}
    pub fn call(&self, _method: &str, _p: Value) -> Result<Value, String> {
        Err("built without tcng-direct".into())
    }
}
