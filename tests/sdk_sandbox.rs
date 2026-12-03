#![cfg(feature = "cli")]

//! N-API guests in `wasmer-sdk` sandboxes that an embedder gives
//! [`NapiExtension`], made for each command: the command's engines charge its
//! context, its guests finish and repeat, and a kill stops JavaScript that
//! never returns.
//!
//! These need the guest `.wasm` files, which `tests/build-test-wasix.sh`
//! builds with `wasixcc`.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::io::AsyncReadExt;
use wasmer_napi::{NapiCtx, NapiExtension};
use wasmer_sdk::{
    CacheConfig, ExitReason, Output, Process, ProcessStdout, RegistryConfig, Sandbox, Stdio,
    Wasmer, WasmerConfig,
};

mod common;
use common::build_wasix_test;

const DEADLINE: Duration = Duration::from_secs(120);

/// What the looping guest prints once its JavaScript runs.
const ENTERED: &[u8] = b"JS_LOOP_ENTERED\n";

/// The N-API context of each command, in the order the commands started.
type Contexts = Arc<Mutex<Vec<NapiCtx>>>;

/// A client with a cache of its own, in the directory returned.
fn client(test: &str) -> (Wasmer, PathBuf) {
    let cache = std::env::temp_dir().join(format!("wasmer-napi-sdk-{test}-{}", std::process::id()));
    let client = Wasmer::with_config(WasmerConfig {
        cache: CacheConfig {
            root: cache.clone(),
            ..CacheConfig::default()
        },
        registry: RegistryConfig {
            offline: true,
            ..RegistryConfig::default()
        },
        ..WasmerConfig::default()
    })
    .expect("a client");
    (client, cache)
}

/// A sandbox that gives each of its commands an N-API context of its own.
async fn sandbox(client: &Wasmer, contexts: &Contexts) -> Sandbox {
    let contexts = contexts.clone();
    client
        .sandboxes()
        .create()
        .workspace(false)
        .extension_per_command(move |scope| {
            let context = NapiCtx::default();
            contexts.lock().unwrap().push(context.clone());
            NapiExtension::for_command(context, scope)
        })
        .await
        .expect("a sandbox")
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(build_wasix_test(name)).expect("a built fixture")
}

/// Runs `wasm` to its end and checks that it printed `marker` and nothing else.
async fn finishes(sandbox: &Sandbox, name: &str, wasm: &[u8], marker: &str) -> (Process, Output) {
    let mut process = sandbox
        .command_wasm(name, wasm.to_vec())
        .stdin(Stdio::Null)
        .stdout(Stdio::Capture)
        .stderr(Stdio::Capture)
        .spawn()
        .await
        .expect("the guest starts");
    let output = tokio::time::timeout(DEADLINE, process.wait())
        .await
        .unwrap_or_else(|_| panic!("{name} did not finish"))
        .expect("the guest ran");
    assert_eq!(output.reason, ExitReason::Exited, "{name}: {output:?}");
    assert_eq!(output.status.code(), 0, "{name}: {output:?}");
    assert_eq!(
        output.stdout.text().unwrap(),
        format!("{marker}\n"),
        "{name}"
    );
    assert!(
        !output.stderr.text().unwrap().contains("FAIL"),
        "{name}: {output:?}"
    );
    (process, output)
}

/// Starts the guest whose JavaScript loops for ever, and returns once it loops.
async fn loops(sandbox: &Sandbox, wasm: &[u8]) -> (Process, ProcessStdout) {
    let mut process = sandbox
        .command_wasm("test_js_infinite_loop", wasm.to_vec())
        .stdin(Stdio::Null)
        .stdout(Stdio::Piped)
        .stderr(Stdio::Capture)
        .spawn()
        .await
        .expect("the guest starts");
    let mut stdout = process.take_stdout().expect("the guest's stdout");
    let mut marker = vec![0; ENTERED.len()];
    tokio::time::timeout(DEADLINE, stdout.read_exact(&mut marker))
        .await
        .expect("the guest did not reach its JavaScript loop")
        .expect("the guest's stdout");
    assert_eq!(marker, ENTERED);
    assert!(process.try_wait().unwrap().is_none(), "the guest loops");
    (process, stdout)
}

/// The command's JavaScript runs, and what it uses is charged to its context.
fn assert_live(context: &NapiCtx) {
    let usage = context.budget().snapshot();
    assert!(context.active_sessions() > 0);
    assert!(usage.live_isolates > 0, "{usage:?}");
    assert!(usage.wasm_linear > 0, "{usage:?}");
    assert!(usage.mem_charged > 0, "{usage:?}");
}

/// Waits for the context to hold nothing of its command any more. The guest's
/// thread drops its store, and with it the isolates the guest never released,
/// a moment after the command's status is known.
async fn assert_retired(context: &NapiCtx) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let usage = context.budget().snapshot();
        let retired = context.active_sessions() == 0
            && usage.live_isolates == 0
            && usage.wasm_linear == 0
            && usage.v8_heap_reserved == 0
            && usage.v8_external == 0
            && usage.mem_charged == 0;
        if retired {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the command's context still holds {usage:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The command was ended by force, after its JavaScript had started.
async fn assert_killed(process: &mut Process, stdout: &mut ProcessStdout) {
    let output = tokio::time::timeout(DEADLINE, process.wait())
        .await
        .expect("the kill did not end the running JavaScript")
        .expect("the guest ran");
    assert_eq!(output.reason, ExitReason::Terminated, "{output:?}");
    assert_eq!(output.status.code(), 128 + 9, "{output:?}");
    let mut rest = String::new();
    tokio::time::timeout(DEADLINE, stdout.read_to_string(&mut rest))
        .await
        .expect("the guest's stdout did not end")
        .expect("the guest's stdout");
    // Whatever it still printed, it did not get back into JavaScript.
    assert!(!rest.contains("RESUME_STATUS=0"), "{rest}");
}

/// Reads standard input until it ends, on 3 pages of memory that its runtime
/// makes for it.
const READS: &str = r#"(module
  (import "env" "memory" (memory 3 3))
  (import "wasi_snapshot_preview1" "fd_read"
    (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 64))
    (i32.store (i32.const 4) (i32.const 64))
    (loop $again
      (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
      (br_if $again (i32.load (i32.const 8))))))"#;

/// The command runs on engines of its own, whose memories its context's
/// budget counts: a guest's memory is charged while it runs, whether it uses
/// N-API or not, and to the byte.
#[tokio::test(flavor = "multi_thread")]
async fn a_commands_memory_is_charged_to_its_context() {
    const MEMORY: u64 = 3 * 65536;
    let (client, cache) = client("memory");
    let contexts = Contexts::default();
    let sandbox = sandbox(&client, &contexts).await;
    let mut process = sandbox
        .command_wasm("reads", wat::parse_str(READS).unwrap())
        .stdin(Stdio::Piped)
        .stdout(Stdio::Null)
        .stderr(Stdio::Capture)
        .spawn()
        .await
        .expect("the guest starts");
    let context = contexts.lock().unwrap()[0].clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    while context.budget().snapshot().wasm_linear != MEMORY {
        let usage = context.budget().snapshot();
        assert!(Instant::now() < deadline, "the guest's memory: {usage:?}");
        assert!(process.try_wait().unwrap().is_none(), "the guest reads");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // The end of its input ends the guest, and its memory is given back.
    drop(process.take_stdin());
    let output = tokio::time::timeout(DEADLINE, process.wait())
        .await
        .expect("the guest did not end with its input")
        .expect("the guest ran");
    assert_eq!(output.status.code(), 0, "{output:?}");
    assert_retired(&context).await;
    sandbox.close().await.unwrap();
    client.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(cache);
}

#[tokio::test(flavor = "multi_thread")]
async fn guests_finish_and_repeat_across_sandboxes() {
    const CASES: [(&str, &str); 3] = [
        ("hello_napi_test", "HELLO_NAPI_TEST_OK=1"),
        ("test_callback", "TEST_CALLBACK_OK=1"),
        ("run_script_test", "RUN_SCRIPT_TEST_OK=1"),
    ];
    let modules = CASES.map(|(name, _)| fixture(name));
    let (client, cache) = client("repeat");
    let contexts = Contexts::default();
    let primary = sandbox(&client, &contexts).await;
    let sibling = sandbox(&client, &contexts).await;

    let mut completed = Vec::new();
    // The same client and sandbox run them again and again, each on a context
    // and engines of its own.
    for index in [0, 1, 2, 2, 1] {
        let (name, marker) = CASES[index];
        completed.push(finishes(&primary, name, &modules[index], marker).await);
    }
    primary.close().await.unwrap();
    // Closing one sandbox leaves the other one's commands alone.
    for (index, (name, marker)) in CASES.into_iter().enumerate() {
        completed.push(finishes(&sibling, name, &modules[index], marker).await);
    }
    sibling.close().await.unwrap();
    client.shutdown().await.unwrap();

    let contexts = contexts.lock().unwrap().clone();
    assert_eq!(
        contexts.len(),
        completed.len(),
        "a context for each command"
    );
    for context in &contexts {
        assert_retired(context).await;
    }
    // A finished command's result stays, also once everything is closed.
    for (mut process, output) in completed {
        assert_eq!(process.wait().await.unwrap(), output);
    }
    let _ = std::fs::remove_dir_all(cache);
}

/// The kill path an embedder relies on: JavaScript that loops makes no system
/// call, so no signal reaches it. The sandbox's kill also calls what
/// `NapiExtension::for_command` asked for, which stops the command's context.
#[tokio::test(flavor = "multi_thread")]
async fn a_kill_stops_running_javascript_and_releases_its_budget() {
    let looping = fixture("test_js_infinite_loop");
    let callback = fixture("test_callback");
    let (client, cache) = client("kill");
    let contexts = Contexts::default();
    let context = |index: usize| contexts.lock().unwrap()[index].clone();
    let primary = sandbox(&client, &contexts).await;
    let sibling = sandbox(&client, &contexts).await;

    let (mut process, mut stdout) = loops(&primary, &looping).await;
    let first = context(0);
    assert_live(&first);
    let (mut other, mut other_stdout) = loops(&sibling, &looping).await;
    let second = context(1);
    assert_live(&second);
    // Other commands run to their end beside JavaScript that never returns.
    finishes(&primary, "test_callback", &callback, "TEST_CALLBACK_OK=1").await;
    assert_live(&first);
    assert!(process.try_wait().unwrap().is_none());

    process.kill().unwrap();
    assert_killed(&mut process, &mut stdout).await;
    assert_retired(&first).await;

    // The kill stopped one command's context: the other still loops, and a
    // new command gets into JavaScript.
    assert_live(&second);
    assert!(other.try_wait().unwrap().is_none());
    finishes(&sibling, "test_callback", &callback, "TEST_CALLBACK_OK=1").await;
    assert_live(&second);

    // Closing a sandbox ends what runs in it the same way.
    tokio::time::timeout(DEADLINE, sibling.close())
        .await
        .expect("closing the sandbox did not end the running JavaScript")
        .unwrap();
    assert_killed(&mut other, &mut other_stdout).await;
    assert_retired(&second).await;

    primary.close().await.unwrap();
    client.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(cache);
}
