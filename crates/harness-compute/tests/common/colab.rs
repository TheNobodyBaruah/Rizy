//! The pretend `colab` program, and what tests can do to its service.

use super::Site;
use harness_compute::Colab;
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};
use tempfile::TempDir;

/// The world that a pretend `colab` program lives in. Dropping it ends all that runs in it.
pub struct World {
    dir: TempDir,
}

impl World {
    /// With somebody signed in who has bought nothing.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("world/computers")).unwrap();
        // Another program writes it. If this one did, starting it could fail while it is still open
        // for writing in a program that another test has just started.
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/common/colab.py");
        let mut install = Command::new("install");
        let done = install
            .args(["-m755", source])
            .arg(dir.path().join("colab"));
        assert!(done.status().unwrap().success());
        let world = Self { dir };
        world.set("signed_in", "");
        world
    }

    pub fn set(&self, name: &str, value: &str) {
        fs::write(self.dir.path().join("world").join(name), value).unwrap();
    }

    pub fn unset(&self, name: &str) {
        fs::remove_file(self.dir.path().join("world").join(name)).unwrap();
    }

    pub fn get(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.dir.path().join("world").join(name)).ok()
    }

    pub fn program(&self) -> PathBuf {
        self.dir.path().join("colab")
    }

    /// The backend with the files of this site. Each call plays another start of Rizy.
    pub fn colab(&self, site: &Site) -> Colab {
        let root = site.dir.path().join("colab");
        let mut colab = Colab::new(&root, &self.program(), site.content.clone());
        colab.poll = Duration::from_millis(20);
        colab
    }

    /// Everything that was asked of the program: its arguments, without the file of sessions.
    pub fn calls(&self) -> Vec<Vec<String>> {
        let args = self.raw_calls().into_iter().map(|call| {
            let args: Vec<String> = serde_json::from_value(call["args"].clone()).unwrap();
            let own = if args[0] == "--config" { 2 } else { 0 };
            args[own..].to_vec()
        });
        args.collect()
    }

    pub fn raw_calls(&self) -> Vec<Value> {
        let calls = self.get("calls").unwrap_or_default();
        let calls = calls
            .lines()
            .map(|line| serde_json::from_str(line).unwrap());
        calls.collect()
    }

    pub fn count(&self, command: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call[0] == command)
            .count()
    }

    /// The computers that exist.
    pub fn computers(&self) -> Vec<PathBuf> {
        let all = fs::read_dir(self.dir.path().join("world/computers")).unwrap();
        all.map(|one| one.unwrap().path()).collect()
    }

    /// Google takes back what is running.
    pub fn take_back(&self) {
        self.call(&["end-all"]);
    }

    pub fn call(&self, args: &[&str]) {
        let done = Command::new(self.program()).args(args).output().unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    /// Waits until this is so.
    pub async fn until(&self, what: &str, mut is_so: impl FnMut() -> bool) {
        let start = Instant::now();
        while !is_so() {
            assert!(start.elapsed() < Duration::from_secs(30), "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new(self.program()).arg("end-all").output();
    }
}
