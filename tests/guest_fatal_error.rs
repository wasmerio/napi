//! `napi_fatal_error` ends the guest that calls it, never the process that
//! hosts it: called by the guest itself or from a callback beneath two levels
//! of JavaScript, and with text that is not in guest memory. Other guests of
//! the process go on, and the ended guest's env can still be released.
//!
//! A host that aborts would take the test binary with it, so each test runs
//! its guests in a child process.

#![cfg(not(target_arch = "wasm32"))]

use std::{sync::mpsc, thread};

use wasmer_engine::{
    AsStoreMut, Engine, Imports, Instance, Memory, Module, RuntimeError, Store, TrapCode,
    TypedFunction, WasmTypeList,
};
use wasmer_napi::NapiCtx;

mod wat_guest;
use wat_guest::in_child;

const SOURCE_PTR: u32 = 4096;
const TEXT_PTR: i32 = 8192;
const NAPI_AUTO_LENGTH: i32 = -1;

const WAT: &str = r#"(module
  (import "napi_extension_wasmer_v0" "unofficial_napi_configure_runtime"
    (func $configure (param i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_create_env"
    (func $create_env (param i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_release_env"
    (func $release_env (param i32 i32) (result i32)))
  (import "napi" "napi_create_string_utf8"
    (func $create_string (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_run_script" (func $run_script (param i32 i32 i32) (result i32)))
  (import "napi" "napi_get_value_int32" (func $get_int32 (param i32 i32 i32) (result i32)))
  (import "napi" "napi_get_global" (func $get_global (param i32 i32) (result i32)))
  (import "napi" "napi_set_named_property"
    (func $set_named_property (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_create_function"
    (func $create_function (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_fatal_error"
    (func $fatal_error (param i32 i32 i32 i32) (result i32)))

  ;; 8 env, 12 scope, 28 string, 32 script result, 48 global, 52 function,
  ;; 72 int out.
  (memory (export "memory") 2)
  (table (export "__indirect_function_table") 3 funcref)
  (global $env (mut i32) (i32.const 0))
  (global $scope (mut i32) (i32.const 0))
  ;; How often guest code ran past a call that led to the fatal error.
  (global $resumed (mut i32) (i32.const 0))
  (data (i32.const 100) "fail\00")
  (data (i32.const 108) "reenter\00")
  (data (i32.const 116) "fail()\00")
  (data (i32.const 124) "addon.c:7\00")
  (data (i32.const 140) "out of luck\00")

  (func $resume
    (global.set $resumed (i32.add (global.get $resumed) (i32.const 1))))

  (func $define (param $name i32) (param $index i32)
    (if (call $create_function (global.get $env) (local.get $name) (i32.const -1)
          (local.get $index) (i32.const 0) (i32.const 52))
      (then unreachable))
    (if (call $get_global (global.get $env) (i32.const 48)) (then unreachable))
    (if (call $set_named_property (global.get $env) (i32.load (i32.const 48))
          (local.get $name) (i32.load (i32.const 52)))
      (then unreachable)))

  (func (export "create")
    (if (call $configure (i32.const 0)) (then unreachable))
    (if (call $create_env (i32.const 8) (i32.const 0) (i32.const 8) (i32.const 12))
      (then unreachable))
    (global.set $env (i32.load (i32.const 8)))
    (global.set $scope (i32.load (i32.const 12)))
    (call $define (i32.const 100) (i32.const 1))
    (call $define (i32.const 108) (i32.const 2)))

  (func (export "release") (result i32)
    (call $release_env (global.get $scope) (i32.const 0)))

  (func (export "resumed") (result i32) (global.get $resumed))

  (func (export "fatal_error") (param i32 i32 i32 i32) (result i32)
    (call $fatal_error (local.get 0) (local.get 1) (local.get 2) (local.get 3))
    (call $resume))

  (func $run (param $ptr i32) (param $len i32) (result i32)
    (if (call $create_string (global.get $env) (local.get $ptr) (local.get $len) (i32.const 28))
      (then unreachable))
    (call $run_script (global.get $env) (i32.load (i32.const 28)) (i32.const 32))
    (call $resume))
  (export "eval" (func $run))

  (func (export "result_int") (result i32)
    (if (call $get_int32 (global.get $env) (i32.load (i32.const 32)) (i32.const 72))
      (then unreachable))
    (i32.load (i32.const 72)))

  ;; fail(): the fatal error, in a callback.
  (func $fail (param i32 i32) (result i32)
    (call $fatal_error (i32.const 124) (i32.const -1) (i32.const 140) (i32.const -1))
    (call $resume))
  ;; reenter(): a callback that runs the script `fail()`.
  (func $reenter (param i32 i32) (result i32)
    (drop (call $run (i32.const 116) (i32.const -1)))
    (i32.const 0))
  (elem (i32.const 1) $fail $reenter)
)"#;

/// The WAT of `guest` for each type it may import `napi_fatal_error` with: with
/// the result that published guests have, and without one, as `node_api.h`
/// declares it.
fn import_types(guest: &str) -> [String; 2] {
    const IMPORT: &str = "(func $fatal_error (param i32 i32 i32 i32) (result i32))";
    assert_eq!(guest.matches(IMPORT).count(), 1);
    // The guest's own code goes on with the `i32` it expects.
    let void = guest
        .replace(IMPORT, "(func $fatal_error_void (param i32 i32 i32 i32))")
        .replace(
            "(memory (export",
            "(func $fatal_error (param i32 i32 i32 i32) (result i32)
               (call $fatal_error_void
                 (local.get 0) (local.get 1) (local.get 2) (local.get 3))
               (i32.const 0))
             (memory (export",
        );
    [guest.to_owned(), void]
}

struct Guest {
    store: Store,
    instance: Instance,
    memory: Memory,
}

impl Guest {
    fn new(ctx: &NapiCtx, engine: &Engine, module: &Module) -> Self {
        let mut store = Store::new(engine.clone());
        let hooks = ctx.runtime_hooks();
        let (imports, state): (Imports, _) = hooks
            .additional_imports(module, &mut store.as_store_mut())
            .expect("failed to create N-API imports");
        let instance = Instance::new(&mut store, module, &imports).expect("instantiate");
        let memory = instance.exports.get_memory("memory").unwrap().clone();
        hooks
            .configure_instance(
                module,
                &mut store.as_store_mut(),
                &instance,
                Some(&memory),
                state,
            )
            .expect("configure instance");
        let mut guest = Self {
            store,
            instance,
            memory,
        };
        let create: TypedFunction<(), ()> = guest.typed("create");
        create.call(&mut guest.store).expect("create trapped");
        guest
    }

    fn typed<A: WasmTypeList, R: WasmTypeList>(&self, name: &str) -> TypedFunction<A, R> {
        self.instance
            .exports
            .get_typed_function(&self.store, name)
            .unwrap()
    }

    fn call0(&mut self, name: &str) -> i32 {
        let function: TypedFunction<(), i32> = self.typed(name);
        function.call(&mut self.store).expect("the guest trapped")
    }

    /// The memory's size now: the host claims pages of its own past the two
    /// the guest starts with.
    fn memory_size(&self) -> i32 {
        self.memory.view(&self.store).data_size() as i32
    }

    fn write(&self, ptr: i32, bytes: &[u8]) {
        self.memory
            .view(&self.store)
            .write(ptr as u64, bytes)
            .unwrap();
    }

    fn eval(&mut self, source: &str) -> Result<i32, RuntimeError> {
        self.write(SOURCE_PTR as i32, source.as_bytes());
        let eval: TypedFunction<(i32, i32), i32> = self.typed("eval");
        eval.call(&mut self.store, SOURCE_PTR as i32, source.len() as i32)
    }

    /// Calls `napi_fatal_error` from the guest itself.
    fn fatal_error(&mut self, location: (i32, i32), message: (i32, i32)) -> RuntimeError {
        let fatal: TypedFunction<(i32, i32, i32, i32), i32> = self.typed("fatal_error");
        fatal
            .call(
                &mut self.store,
                location.0,
                location.1,
                message.0,
                message.1,
            )
            .expect_err("napi_fatal_error returned to its guest")
    }

    /// Checks that `error` is an abort of this guest, which ran nothing after
    /// the fatal error, and that its env can be released.
    fn assert_ended(mut self, error: &RuntimeError) {
        assert_eq!(
            error.trap_code(),
            Some(TrapCode::UnreachableCodeReached),
            "{error:?}"
        );
        assert_eq!(self.call0("resumed"), 0, "the guest went on");
        assert_eq!(self.call0("release"), 0);
    }

    fn assert_works(mut self) {
        assert_eq!(self.eval("6 * 7").expect("eval trapped"), 0);
        assert_eq!(self.call0("result_int"), 42);
        assert_eq!(self.call0("release"), 0);
    }
}

/// A guest for each of the [`import_types`].
fn setup() -> [(NapiCtx, Engine, Module); 2] {
    import_types(WAT).map(|wat| {
        let store = Store::default();
        let module = Module::new(&store, wat::parse_str(wat).unwrap()).unwrap();
        (NapiCtx::default(), store.engine().clone(), module)
    })
}

#[test]
fn a_fatal_error_ends_only_its_guest() {
    let stderr = in_child("a_fatal_error_ends_only_its_guest", || {
        for (ctx, engine, module) in setup() {
            // A guest that lives through the fatal error of another one.
            let (created, wait_created) = mpsc::channel();
            let (ended, wait_ended) = mpsc::channel::<()>();
            let neighbour = {
                let (ctx, engine, module) = (ctx.clone(), engine.clone(), module.clone());
                thread::spawn(move || {
                    let guest = Guest::new(&ctx, &engine, &module);
                    created.send(()).unwrap();
                    wait_ended.recv().unwrap();
                    guest.assert_works();
                })
            };
            wait_created.recv().unwrap();

            let mut guest = Guest::new(&ctx, &engine, &module);
            let error = guest.fatal_error((124, NAPI_AUTO_LENGTH), (140, 6));
            guest.assert_ended(&error);
            ended.send(()).unwrap();
            neighbour.join().unwrap();
            // And one that comes after it, on its thread.
            Guest::new(&ctx, &engine, &module).assert_works();
        }
    });
    if let Some(stderr) = stderr {
        let line = "FATAL ERROR: location=addon.c:7, message=out of\n";
        assert_eq!(stderr.matches(line).count(), 2, "{stderr}");
    }
}

#[test]
fn a_fatal_error_in_a_nested_callback_ends_the_whole_guest() {
    let stderr = in_child(
        "a_fatal_error_in_a_nested_callback_ends_the_whole_guest",
        || {
            for (ctx, engine, module) in setup() {
                let mut guest = Guest::new(&ctx, &engine, &module);
                // Guest, JavaScript, guest, JavaScript, guest: no guest frame goes
                // on, whatever the JavaScript between them catches.
                let error = guest
                    .eval("try { reenter(); } catch {} finally { 0 }")
                    .expect_err("the guest went on after the fatal error");
                guest.assert_ended(&error);
                // The thread's next guest gets no error left from this one.
                Guest::new(&ctx, &engine, &module).assert_works();
            }
        },
    );
    if let Some(stderr) = stderr {
        let line = "FATAL ERROR: location=addon.c:7, message=out of luck\n";
        assert_eq!(stderr.matches(line).count(), 2, "{stderr}");
    }
}

#[test]
fn a_fatal_error_with_bad_text_ends_only_its_guest() {
    let stderr = in_child("a_fatal_error_with_bad_text_ends_only_its_guest", || {
        let [(ctx, engine, module), _] = setup();
        type Text = (i32, i32);
        let cases: [fn(i32) -> (Text, Text); 4] = [
            // Null, whatever the length.
            |_| ((0, NAPI_AUTO_LENGTH), (0, 5)),
            // Past the end of memory, and up to the end of the address space.
            |size| ((size, NAPI_AUTO_LENGTH), (size, 1)),
            |_| ((-1, NAPI_AUTO_LENGTH), (-1, -2)),
            // From inside memory to past its end, and with no NUL before it.
            |size| ((size - 4, 5), (size - 4, NAPI_AUTO_LENGTH)),
        ];
        for case in cases {
            let mut guest = Guest::new(&ctx, &engine, &module);
            let size = guest.memory_size();
            guest.write(size - 4, b"tail");
            let (location, message) = case(size);
            let error = guest.fatal_error(location, message);
            guest.assert_ended(&error);
        }
        // Text longer than what is printed, with and without a length.
        for len in [NAPI_AUTO_LENGTH, 60_000, -2] {
            let mut guest = Guest::new(&ctx, &engine, &module);
            guest.write(TEXT_PTR, &[b'x'; 60_000]);
            let error = guest.fatal_error((TEXT_PTR, 4), (TEXT_PTR, len));
            guest.assert_ended(&error);
        }
        // Text that ends where memory does, and an empty one.
        let mut guest = Guest::new(&ctx, &engine, &module);
        let end = guest.memory_size() - 4;
        guest.write(end, b"end\0");
        let error = guest.fatal_error((end, NAPI_AUTO_LENGTH), (end, 0));
        guest.assert_ended(&error);
        Guest::new(&ctx, &engine, &module).assert_works();
    });
    if let Some(stderr) = stderr {
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("FATAL ERROR"))
            .collect();
        let unreadable = "FATAL ERROR: location=(unreadable), message=(unreadable)";
        let capped = format!("FATAL ERROR: location=xxxx, message={}", "x".repeat(4096));
        assert_eq!(
            lines,
            [
                "FATAL ERROR: location=(null), message=(null)",
                unreadable,
                unreadable,
                unreadable,
                &capped,
                &capped,
                &capped,
                "FATAL ERROR: location=end, message=",
            ]
        );
    }
}

/// WASIX programs: the process of the one that fails ends with the status of
/// an `unreachable`, also when a callback fails, and another one that runs
/// meanwhile, in the same sandbox, ends as it would have.
#[cfg(feature = "cli")]
#[test]
fn a_fatal_error_ends_its_wasix_process_with_a_status() {
    use wasmer_napi::NapiExtension;
    use wasmer_sdk::{CacheConfig, RegistryConfig, Stdio, Wasmer, WasmerConfig};

    /// 128 + SIGILL, what WASIX reports for a guest that aborts by a trap.
    const ABORTED: i32 = 132;
    // Both exit with 0 if the fatal error returns to them.
    const FAILS: &str = r#"(module
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (import "napi" "napi_fatal_error"
        (func $fatal_error (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (func (export "_start")
        (drop (call $fatal_error (i32.const 0) (i32.const -1) (i32.const 0) (i32.const -1)))
        (call $exit (i32.const 0))))"#;
    const FAILS_IN_A_CALLBACK: &str = r#"(module
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (import "napi" "napi_wasm_init_env" (func $init (result i32)))
      (import "napi" "napi_create_function"
        (func $create_function (param i32 i32 i32 i32 i32 i32) (result i32)))
      (import "napi" "napi_call_function"
        (func $call_function (param i32 i32 i32 i32 i32 i32) (result i32)))
      (import "napi" "napi_get_global" (func $get_global (param i32 i32) (result i32)))
      (import "napi" "napi_fatal_error"
        (func $fatal_error (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (table (export "__indirect_function_table") 2 funcref)
      (elem (i32.const 1) $fail)
      (func $fail (param i32 i32) (result i32)
        (call $fatal_error (i32.const 0) (i32.const -1) (i32.const 0) (i32.const -1)))
      (func (export "_start")
        (local $env i32)
        (local.set $env (call $init))
        (drop (call $create_function (local.get $env) (i32.const 0) (i32.const 0)
          (i32.const 1) (i32.const 0) (i32.const 16)))
        (drop (call $get_global (local.get $env) (i32.const 20)))
        (drop (call $call_function (local.get $env) (i32.load (i32.const 20))
          (i32.load (i32.const 16)) (i32.const 0) (i32.const 0) (i32.const 24)))
        (call $exit (i32.const 0))))"#;
    /// Reads standard input until it ends, and exits with 7.
    const READS: &str = r#"(module
      (import "wasi_snapshot_preview1" "fd_read"
        (func $fd_read (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (import "napi" "napi_wasm_init_env" (func $init (result i32)))
      (memory (export "memory") 1)
      (func (export "_start")
        (if (i32.eqz (call $init)) (then unreachable))
        (i32.store (i32.const 0) (i32.const 64))
        (i32.store (i32.const 4) (i32.const 64))
        (loop $again
          (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
          (br_if $again (i32.load (i32.const 8))))
        (call $exit (i32.const 7))))"#;

    async fn guests() {
        let cache = std::env::temp_dir().join(format!("wasmer-napi-fatal-{}", std::process::id()));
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
        let sandbox = client
            .sandboxes()
            .create()
            .workspace(false)
            .extension_per_command(|scope| NapiExtension::for_command(NapiCtx::default(), scope))
            .await
            .expect("a sandbox");
        let start = async |name: &str, wat: &str, stdin: Stdio| {
            sandbox
                .command_wasm(name, wat::parse_str(wat).unwrap())
                .stdin(stdin)
                .stdout(Stdio::Null)
                .stderr(Stdio::Capture)
                .spawn()
                .await
                .expect("the guest starts")
        };
        let mut neighbour = start("reads", READS, Stdio::Piped).await;
        for (name, wat) in [
            ("fails", FAILS),
            ("fails-in-a-callback", FAILS_IN_A_CALLBACK),
        ] {
            for wat in import_types(wat) {
                let output = start(name, &wat, Stdio::Null).await.wait().await;
                let output = output.expect("the guest ran");
                assert_eq!(output.status.code(), ABORTED, "{name}: {output:?}\n{wat}");
            }
        }
        assert!(neighbour.try_wait().unwrap().is_none(), "the guest reads");
        drop(neighbour.take_stdin());
        let output = neighbour.wait().await.expect("the guest ran");
        assert_eq!(output.status.code(), 7, "{output:?}");
        sandbox.close().await.unwrap();
        client.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(cache);
    }

    in_child("a_fatal_error_ends_its_wasix_process_with_a_status", || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(guests());
    });
}
