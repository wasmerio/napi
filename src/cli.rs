//! The standalone runner: runs a WASIX guest that imports N-API in a
//! `wasmer-sdk` sandbox, with [`NapiExtension`] given as one of the sandbox's
//! extensions. `napi_wasmer` and the integration tests run guests with it.

use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt};
use wasmer_c_api_imports_extension::WasmCapiExtension;
#[cfg(feature = "cli-llvm")]
use wasmer_engine::sys::LLVM;
use wasmer_engine::sys::{CompilerConfig, Cranelift, EngineBuilder, Features, Target};
use wasmer_sdk::{
    CacheConfig, Command, EngineFactory, MountMode, NetworkPolicy, RegistryConfig, Sandbox, Stdio,
    Wasmer, WasmerConfig,
};

use crate::{NapiCtx, NapiExtension};

#[derive(Debug, Clone)]
pub struct GuestMount {
    pub host_path: PathBuf,
    pub guest_path: PathBuf,
}

#[derive(Clone, Copy)]
enum CliCompiler {
    Cranelift,
    #[cfg(feature = "cli-llvm")]
    Llvm,
}

impl CliCompiler {
    fn from_env() -> Result<Self> {
        match std::env::var("WASMER_NAPI_COMPILER") {
            Ok(name) => match name.as_str() {
                "cranelift" => Ok(Self::Cranelift),
                #[cfg(feature = "cli-llvm")]
                "llvm" => Ok(Self::Llvm),
                #[cfg(not(feature = "cli-llvm"))]
                "llvm" => anyhow::bail!("LLVM requires building with --features cli-llvm"),
                _ => anyhow::bail!("WASMER_NAPI_COMPILER must be cranelift or llvm"),
            },
            Err(std::env::VarError::NotPresent) => {
                #[cfg(feature = "cli-llvm")]
                return Ok(Self::Llvm);
                #[cfg(not(feature = "cli-llvm"))]
                return Ok(Self::Cranelift);
            }
            Err(error) => Err(error.into()),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Cranelift => "cranelift",
            #[cfg(feature = "cli-llvm")]
            Self::Llvm => "llvm",
        }
    }

    /// An engine that compiles modules using `features`, and every feature the
    /// compiler supports besides: the SDK does not validate a module to learn
    /// its features. The sandbox gives each command a copy of it that charges
    /// guest memory to the command's N-API budget ([`NapiExtension::for_command`]).
    fn engine(self, features: &Features) -> wasmer_engine::Engine {
        match self {
            Self::Cranelift => engine_with(Cranelift::default(), features),
            #[cfg(feature = "cli-llvm")]
            Self::Llvm => engine_with(LLVM::default(), features),
        }
    }
}

/// An engine of `config` with `features` and every feature `config` supports.
fn engine_with(
    config: impl CompilerConfig + 'static,
    features: &Features,
) -> wasmer_engine::Engine {
    let mut enabled = config.supported_features_for_target(&Target::default());
    enabled.extend(features);
    EngineBuilder::new(config)
        .set_features(Some(enabled))
        .engine()
        .into()
}

/// Where the runner keeps what it compiled, one directory per compiler.
fn cache_dir(compiler: CliCompiler) -> PathBuf {
    std::env::var_os("WASMER_NAPI_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("wasmer-napi-cache"))
        .join(compiler.name())
}

/// A client that compiles with `compiler`, keeps compiled modules in
/// [`cache_dir`] and asks no registry: the runner loads one module from a file.
fn client(compiler: CliCompiler) -> Result<Wasmer> {
    Wasmer::with_config(WasmerConfig {
        cache: CacheConfig {
            root: cache_dir(compiler),
            compiled_modules: true,
        },
        registry: RegistryConfig {
            offline: true,
            ..RegistryConfig::default()
        },
        engine: Some(EngineFactory::new(move |features| {
            Ok(compiler.engine(features))
        })),
        ..WasmerConfig::default()
    })
    .context("failed to create the Wasmer client")
}

/// The guest path of each mount without `.` and `..`, which must not lead
/// above the root.
fn normalized_mounts(mounts: &[GuestMount]) -> Result<Vec<GuestMount>> {
    mounts
        .iter()
        .map(|mount| {
            let mut guest = PathBuf::from("/");
            for component in mount.guest_path.components() {
                match component {
                    Component::RootDir => guest = PathBuf::from("/"),
                    Component::CurDir => {}
                    Component::Normal(part) => guest.push(part),
                    Component::ParentDir => {
                        if !guest.pop() {
                            anyhow::bail!(
                                "guest mount path escapes the root: {}",
                                mount.guest_path.display()
                            );
                        }
                    }
                    Component::Prefix(_) => {
                        anyhow::bail!("platform-specific guest mount prefixes are unsupported")
                    }
                }
            }
            Ok(GuestMount {
                host_path: mount.host_path.clone(),
                guest_path: guest,
            })
        })
        .collect()
}

/// The mounts in the order a sandbox takes them.
///
/// A mount at `/` becomes a layer below the sandbox's writable root: the guest
/// reads the host directory and its changes stay in the sandbox. The first of
/// several is on top, and a sandbox puts each later layer on top of the
/// earlier ones, so they go in reverse. Every other mount is the host
/// directory itself, which the guest writes to.
fn sandbox_mounts(mounts: &[GuestMount]) -> Result<Vec<GuestMount>> {
    let (mut roots, others): (Vec<_>, Vec<_>) = normalized_mounts(mounts)?
        .into_iter()
        .partition(|mount| mount.guest_path == Path::new("/"));
    roots.reverse();
    roots.extend(others);
    Ok(roots)
}

/// The network the kernel gives its guests on this host: the host's own where
/// the kernel has one.
#[cfg(unix)]
const NETWORK: NetworkPolicy = NetworkPolicy::Native;
#[cfg(not(unix))]
const NETWORK: NetworkPolicy = NetworkPolicy::Disabled;

/// A sandbox whose commands start in `/`, see `mounts`, and get N-API from
/// `ctx` and the WebAssembly C API imports.
async fn sandbox(client: &Wasmer, ctx: &NapiCtx, mounts: &[GuestMount]) -> Result<Sandbox> {
    let ctx = ctx.clone();
    let mut sandbox = client
        .sandboxes()
        .create()
        .workspace(false)
        .network(NETWORK)
        .extension_per_command(WasmCapiExtension::for_command)
        // Every command draws on the caller's context: its budget and limits,
        // and the control that stops its JavaScript.
        .extension_per_command(move |scope| NapiExtension::for_command(ctx.clone(), scope));
    for mount in sandbox_mounts(mounts)? {
        sandbox = sandbox.mount_host_dir(mount.guest_path, mount.host_path, MountMode::ReadWrite);
    }
    sandbox.await.context("failed to create the sandbox")
}

/// What one run of a guest is given.
struct Guest<'a> {
    ctx: &'a NapiCtx,
    wasm_path: &'a Path,
    program_name: &'a str,
    args: &'a [String],
    mounts: &'a [GuestMount],
    envs: &'a [(String, String)],
    current_dir: Option<&'a Path>,
}

impl Guest<'_> {
    /// The guest's module as a command of `sandbox`. A text module is accepted
    /// as a binary one is.
    fn command(&self, sandbox: &Sandbox) -> Result<Command> {
        let wasm = std::fs::read(self.wasm_path)
            .with_context(|| format!("failed to read wasm file at {}", self.wasm_path.display()))?;
        let wasm = wasmer_engine::wat2wasm(&wasm).context("failed to parse wasm module")?;
        let mut command = sandbox.command_wasm(self.program_name, wasm.into_owned());
        command.args(self.args.iter().cloned());
        for (key, value) in self.envs {
            command.env(key, value);
        }
        if let Some(dir) = self.current_dir {
            command.current_dir(dir);
        }
        Ok(command)
    }

    /// Runs `run` with a client and a sandbox for this guest, on a thread and a
    /// runtime of this function's own: the caller may be on any thread, inside
    /// a runtime or not. The guest itself runs on the sandbox's threads.
    fn run<T: Send>(
        &self,
        run: impl AsyncFnOnce(&Wasmer, &Sandbox) -> Result<T> + Send,
    ) -> Result<T> {
        let compiler = CliCompiler::from_env()?;
        std::thread::scope(|scope| {
            let driver = std::thread::Builder::new()
                .name("napi-runner".into())
                .spawn_scoped(scope, || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("failed to create the runner's tokio runtime")?;
                    runtime.block_on(async {
                        let client = client(compiler)?;
                        let sandbox = sandbox(&client, self.ctx, self.mounts).await?;
                        run(&client, &sandbox).await
                    })
                })
                .context("failed to start the thread that runs the guest")?;
            driver
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}

pub fn run_wasix_main_capture_stdio(
    wasm_path: &Path,
    args: &[String],
    extra_mounts: &[GuestMount],
) -> Result<(i32, String, String)> {
    let ctx = NapiCtx::default();
    run_wasix_main_capture_stdio_with_ctx(&ctx, wasm_path, args, extra_mounts)
}

/// Runs the guest's `_start` and returns its exit code with what it wrote to
/// stdout and stderr, which also goes to the host's own.
pub fn run_wasix_main_capture_stdio_with_ctx(
    ctx: &NapiCtx,
    wasm_path: &Path,
    args: &[String],
    extra_mounts: &[GuestMount],
) -> Result<(i32, String, String)> {
    let guest = Guest {
        ctx,
        wasm_path,
        program_name: "guest-test",
        args,
        mounts: extra_mounts,
        envs: &[],
        current_dir: None,
    };
    guest.run(async |client, sandbox| {
        let mut command = guest.command(sandbox)?;
        command
            .stdin(Stdio::Null)
            .stdout(Stdio::Piped)
            .stderr(Stdio::Piped);
        let mut process = command.spawn().await.context(FAILED_TO_RUN)?;
        let stdout = process.take_stdout().context("the guest has no stdout")?;
        let stderr = process.take_stderr().context("the guest has no stderr")?;
        let (stdout, stderr, output) = tokio::join!(
            tee(stdout, io::stdout()),
            tee(stderr, io::stderr()),
            process.wait(),
        );
        let exit_code = output.context(FAILED_TO_RUN)?.status.code();
        sandbox
            .close()
            .await
            .context("failed to close the sandbox")?;
        client
            .shutdown()
            .await
            .context("failed to shut the client down")?;
        Ok((exit_code, stdout?, stderr?))
    })
}

const FAILED_TO_RUN: &str = "failed to run WASIX module in the sandbox";

/// Passes what the guest writes to `guest` on to `host`, and returns a copy.
///
/// It reads to the guest's end of file whatever `host` does, so that a guest
/// never waits for a host that stopped reading. The first error that writing
/// to `host` met is the result then: the guest may have ignored it.
async fn tee(mut guest: impl AsyncRead + Unpin, mut host: impl Write) -> Result<String> {
    let mut captured = Vec::new();
    let mut failed = None;
    let mut chunk = [0; 8192];
    loop {
        let read = guest
            .read(&mut chunk)
            .await
            .context("failed reading WASIX stdio")?;
        if read == 0 {
            break;
        }
        captured.extend_from_slice(&chunk[..read]);
        if failed.is_none() {
            failed = host
                .write_all(&chunk[..read])
                .and_then(|()| host.flush())
                .err();
        }
    }
    if let Some(error) = failed {
        return Err(error).context("failed writing drained WASIX stdio");
    }
    String::from_utf8(captured).context("WASIX stdio was not valid UTF-8")
}

/// Runs the guest's `_start` on the host's own stdin, stdout and stderr, and
/// returns its exit code. A terminal on stdin becomes the guest's console, in
/// raw mode while the guest runs, and the host's SIGINT goes to the guest.
pub fn run_wasix_main_with_ctx(
    ctx: &NapiCtx,
    wasm_path: &Path,
    program_name: &str,
    args: &[String],
    extra_mounts: &[GuestMount],
    envs: &[(String, String)],
    current_dir: Option<&Path>,
) -> Result<i32> {
    let guest = Guest {
        ctx,
        wasm_path,
        program_name,
        args,
        mounts: extra_mounts,
        envs,
        current_dir,
    };
    guest.run(async |_client, sandbox| {
        let mut command = guest.command(sandbox)?;
        command
            .stdin(Stdio::Inherit)
            .stdout(Stdio::Inherit)
            .stderr(Stdio::Inherit)
            .host_console(true);
        // Listening before the guest starts, so that no SIGINT ends the host.
        #[cfg(unix)]
        let interrupts = Interrupts::listen().context("cannot install signal handlers")?;
        let mut process = command.spawn().await.context(FAILED_TO_RUN)?;
        // Both end with this scope, however it is left: the terminal gets its
        // settings back and the host's SIGINT its default.
        #[cfg(unix)]
        let _interrupts = interrupts.forward_to(process.handle());
        #[cfg(unix)]
        let _raw = match raw_terminal() {
            Ok(raw) => raw,
            Err(error) => {
                let _ = process.kill();
                return Err(error);
            }
        };
        let output = process.wait().await.context(FAILED_TO_RUN)?;
        // The client is left as it is. A host stdin read may still wait on a
        // thread of its own after the guest closed its terminal, and shutting
        // the client down would wait for that read although the guest exited.
        Ok(output.status.code())
    })
}

/// Puts the host's terminal in raw mode until the result is dropped, if stdin
/// is one: the sandbox then made it the guest's console, whose line discipline
/// is the kernel's.
#[cfg(unix)]
fn raw_terminal() -> Result<Option<wasmer_sdk::wasix::terminal::RawMode>> {
    use wasmer_sdk::wasix::terminal::HostTerminal;

    HostTerminal::detect()
        .as_ref()
        .map(HostTerminal::raw)
        .transpose()
        .context("cannot put the terminal in raw mode")
}

/// The host's SIGINTs, from when it started listening.
#[cfg(unix)]
struct Interrupts(tokio::signal::unix::Signal);

#[cfg(unix)]
impl Interrupts {
    fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        signal(SignalKind::interrupt()).map(Self)
    }

    /// Sends each SIGINT to `process` instead of ending the host with it,
    /// until the result is dropped.
    fn forward_to(mut self, process: wasmer_sdk::ProcessHandle) -> InterruptForwarder {
        InterruptForwarder(tokio::spawn(async move {
            while self.0.recv().await.is_some() {
                let _ = process.signal(2);
            }
        }))
    }
}

#[cfg(unix)]
struct InterruptForwarder(tokio::task::JoinHandle<()>);

#[cfg(unix)]
impl Drop for InterruptForwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn run_wasix_main_capture_stdout(
    wasm_path: &Path,
    args: &[String],
    extra_mounts: &[GuestMount],
) -> Result<(i32, String)> {
    let ctx = NapiCtx::default();
    run_wasix_main_capture_stdout_with_ctx(&ctx, wasm_path, args, extra_mounts)
}

pub fn run_wasix_main_capture_stdout_with_ctx(
    ctx: &NapiCtx,
    wasm_path: &Path,
    args: &[String],
    extra_mounts: &[GuestMount],
) -> Result<(i32, String)> {
    let (exit_code, stdout, _stderr) =
        run_wasix_main_capture_stdio_with_ctx(ctx, wasm_path, args, extra_mounts)?;
    Ok((exit_code, stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(guest: &str) -> GuestMount {
        GuestMount {
            host_path: PathBuf::from("/host").join(guest.trim_start_matches('/')),
            guest_path: PathBuf::from(guest),
        }
    }

    #[test]
    fn mounts_are_normalized_and_cannot_leave_the_root() {
        let normalized = normalized_mounts(&[mount("/a/./b/../c"), mount("relative")]).unwrap();
        assert_eq!(normalized[0].guest_path, Path::new("/a/c"));
        assert_eq!(normalized[1].guest_path, Path::new("/relative"));
        assert!(normalized_mounts(&[mount("/a/../..")]).is_err());
    }

    #[test]
    fn the_first_root_mount_is_the_top_layer() {
        let first = GuestMount {
            host_path: PathBuf::from("/host/first"),
            guest_path: PathBuf::from("/"),
        };
        let second = GuestMount {
            host_path: PathBuf::from("/host/second"),
            guest_path: PathBuf::from("/a/.."),
        };
        let mounts = sandbox_mounts(&[first, mount("/app"), second, mount("/lib")]).unwrap();
        let hosts: Vec<_> = mounts
            .iter()
            .map(|mount| mount.host_path.to_str().unwrap())
            .collect();
        // A sandbox puts each later root layer on top of the earlier ones.
        assert_eq!(
            hosts,
            ["/host/second", "/host/first", "/host/app", "/host/lib"]
        );
    }

    /// A host output that takes `accepts` bytes and then fails.
    struct Host {
        written: Vec<u8>,
        accepts: usize,
    }

    impl Write for Host {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.written.len() + data.len() > self.accepts {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "capture output closed",
                ));
            }
            self.written.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn capture_copies_what_the_guest_wrote_to_the_host() {
        let mut host = Host {
            written: Vec::new(),
            accepts: usize::MAX,
        };
        assert_eq!(tee(&b"abcd"[..], &mut host).await.unwrap(), "abcd");
        assert_eq!(host.written, b"abcd");
        assert!(tee(&[0xff][..], &mut host).await.is_err());
    }

    #[tokio::test]
    async fn capture_reports_host_output_errors_even_if_the_guest_ignores_them() {
        let mut host = Host {
            written: Vec::new(),
            accepts: 0,
        };
        let error = tee(&b"hello"[..], &mut host).await.unwrap_err();
        assert!(
            error
                .chain()
                .any(|error| error.to_string() == "capture output closed")
        );
    }

    /// Runs a guest that needs no N-API through the whole path: the client,
    /// the sandbox with both extensions, the module cache and the capture.
    #[test]
    fn a_text_module_runs_in_a_sandbox_and_is_captured() {
        let dir = std::env::temp_dir().join(format!(
            "wasmer-napi-cli-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wasm = dir.join("hello.wat");
        std::fs::write(
            &wasm,
            r#"(module
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $write (param i32 i32 i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
                (memory (export "memory") 1)
                (data (i32.const 32) "hello")
                (func (export "_start")
                    (i32.store (i32.const 0) (i32.const 32))
                    (i32.store (i32.const 4) (i32.const 5))
                    (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
                    (drop (call $write (i32.const 2) (i32.const 0) (i32.const 1) (i32.const 8)))
                    (call $exit (i32.const 3))))"#,
        )
        .unwrap();
        let ctx = NapiCtx::default();
        for _ in 0..2 {
            let (exit_code, stdout, stderr) =
                run_wasix_main_capture_stdio_with_ctx(&ctx, &wasm, &[], &[]).unwrap();
            assert_eq!(
                (exit_code, stdout.as_str(), stderr.as_str()),
                (3, "hello", "hello")
            );
        }
        // Nothing of the runs stays charged to the caller's context.
        assert_eq!(ctx.budget().snapshot().wasm_linear, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
