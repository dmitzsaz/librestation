//! A simulated station in its own socket directory, with no llmd or hardware.
use ls_ipc::Client;
use serde_json::{json, Value};
use std::{
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

struct Station(Child);
impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < end, "station timeout");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn one_owner_and_ringing_survives_a_crash() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let dir = tmp.path();
    let path = dir.join("maind.json");
    let audio = dir.join("audio");
    std::fs::write(
        &path,
        json!({
            "timer":{"state_file":dir.join("timers.json")},
            "hardware":{"mode":"sim","playback":format!("files:{}",audio.display())},
            "voice":{"enabled":true}
        })
        .to_string(),
    )
    .unwrap();
    let spawn = || {
        Station(
            Command::new(env!("CARGO_BIN_EXE_ls-maind"))
                .args(["--config", path.to_str().unwrap()])
                .env("LS_RUN_DIR", dir)
                .spawn()
                .unwrap(),
        )
    };
    let connect = || Client::connect(dir.join("maind.sock"), |_| {}, || {});
    let start = || {
        let daemon = spawn();
        wait_for(|| connect().is_ok());
        (daemon, connect().unwrap())
    };
    let call = |c: &Client, m: &str, p: Value| c.call(m, p, Duration::from_secs(2)).unwrap();
    let (owner, c) = start();
    let mut second = spawn();
    wait_for(|| second.0.try_wait().unwrap().is_some_and(|s| !s.success()));
    let timer = call(&c, "timer.start", json!({"seconds":1}));
    assert!(c
        .call("timer.cancel", json!({"id":null}), Duration::from_secs(2))
        .is_err());
    wait_for(|| call(&c, "timer.list", Value::Null)["ringing"]["id"] == timer["id"]);
    call(&c, "settings.set", json!({"time_format":"12h"}));
    assert_eq!(
        call(&connect().unwrap(), "timer.list", Value::Null)["ringing_ids"],
        json!([timer["id"]])
    );
    // Audio was written by maind, without an assistant connected.
    wait_for(|| {
        std::fs::read_dir(&audio)
            .is_ok_and(|mut files| files.any(|f| f.unwrap().metadata().unwrap().len() > 1024))
    });
    drop(owner);
    let (_owner, c) = start();
    assert_eq!(call(&c, "settings.get", Value::Null)["time_format"], "12h");
    assert_eq!(
        call(&c, "timer.list", Value::Null)["ringing"]["id"],
        timer["id"]
    );
    assert_eq!(
        call(&c, "timer.cancel", json!({"id":timer["id"]}))["cancelled"][0],
        timer
    );
    assert_eq!(
        call(&c, "timer.list", Value::Null)["ringing_ids"],
        json!([])
    );
}
