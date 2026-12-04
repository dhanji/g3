//! `CodeExecutor::with_env`: every command the executor runs sees the extra variables (g3's shell tool sets
//! G3_SESSION_ID, so a tool the agent runs can name the session it is in — collider's `bin/kirk log --session`).

use std::sync::Mutex;

use g3_execution::{CodeExecutor, OutputReceiver};

#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl OutputReceiver for Lines {
    fn on_output_line(&self, line: &str) {
        self.0.lock().unwrap().push(line.to_string());
    }
}

#[tokio::test]
async fn a_command_sees_the_executors_env() {
    let rec = Lines::default();
    let r = CodeExecutor::new()
        .with_env("G3_ENV_PROBE_X", "kirk_0123456789abcdef")
        .execute_bash_streaming_in_dir("echo \"sid=$G3_ENV_PROBE_X\"", &rec, None)
        .await
        .unwrap();
    assert!(r.stdout.contains("sid=kirk_0123456789abcdef"), "{:?}", r.stdout);
}

#[tokio::test]
async fn without_it_nothing_is_added() {
    let rec = Lines::default();
    let r = CodeExecutor::new()
        .execute_bash_streaming_in_dir("echo \"sid=${G3_ENV_PROBE_X:-none}\"", &rec, None)
        .await
        .unwrap();
    assert!(r.stdout.contains("sid=none"), "{:?}", r.stdout);
}
