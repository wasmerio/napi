//! N-API as an instance extension.

use std::sync::Arc;

use wasmer_engine::{Imports, Instance, Memory, Module, RuntimeError, StoreMut};
use wasmer_extension::{CommandScope, InstanceAttachment, InstanceContext, InstanceExtension};

use crate::{NapiCtx, NapiInstantiationState, NapiRuntimeHooks};

/// The stack a thread that runs a guest needs.
///
/// A runtime polls a guest from deep inside its own futures, and V8 runs on
/// that same stack below them, with up to a megabyte of JavaScript frames. A
/// thread of Rust's default 2 MiB overflows before the guest's first import
/// in a debug build of the WASIX v2 machine. The pages are only committed as
/// they are used.
pub const GUEST_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Names the engines whose tunables charge a budget, in the key of a compiled
/// module: the tunables decide how a module reaches its memory.
#[cfg(not(target_arch = "wasm32"))]
const BUDGETED_ENGINES: &str = "napi-budgeted-tunables";

/// Gives guests their N-API imports.
///
/// Register it with what instantiates the guests, such as a WASIX v2 machine's
/// builder (`MachineBuilder::instantiation_hook`). The machine then asks it for
/// the imports of every instance it creates: a process's main module, each of
/// its threads, the images it `execve`s. An instance whose module imports no
/// N-API function gets nothing and costs nothing.
///
/// Every instance of one extension draws on the extension's [`NapiCtx`]: its budget, its
/// environment ids and its runtime control. Use one extension per application.
///
/// A runtime that makes its extensions for each command, as a `wasmer-sdk`
/// sandbox does (`SandboxBuilder::extension_per_command`), gets what follows
/// from [`NapiExtension::for_command`]. An embedder that registers
/// [`NapiExtension::new`] provides it itself.
///
/// # What the embedder provides
///
/// **Stack.** V8 runs on the stack of the thread that polls the guest, below
/// the frames of the machine's executor. It takes up to 984 KiB from where the
/// guest's first import finds it, less when the thread has less left, and
/// then throws a `RangeError`. A thread that runs a guest therefore needs the
/// executor's depth plus about 1.2 MiB. A debug build of the machine alone
/// goes several megabytes deep: give guest threads a large stack there
/// ([`GUEST_STACK_BYTES`], with `MachineBuilder::task_executor`).
///
/// **Engines that charge the budget.** Guest memory counts against the
/// context's budget only when the engine that instantiates the guest has the
/// budget's tunables ([`crate::budgeted_tunables`]).
///
/// **A kill that stops JavaScript.** A signal reaches a guest at its next
/// system call, which JavaScript that loops never makes. What ends the
/// application by force also calls [`crate::NapiRuntimeControl::terminate_all`].
///
/// **A runtime whose other threads finish the guest's waits.** JavaScript
/// calls guest functions from inside V8's frames, which cannot be suspended,
/// so the thread stays in such a call until the guest function returns. While
/// the guest function waits in a syscall, the thread sleeps: the wait has to
/// be finished by another thread, such as a worker of a multi-thread tokio
/// runtime, its blocking pool or a timer thread. A task that only this
/// thread's executor can run does not progress meanwhile, so a guest function
/// that JavaScript calls must not wait for one (for a child process that the
/// machine runs on this same thread, say).
///
/// # Limits
///
/// - A guest function that JavaScript calls is not one of the machine's own
///   calls into the guest. It can make syscalls, exit and be interrupted, but
///   it cannot unwind and rewind its stack: no `fork` and no `setjmp` built
///   on asyncify from inside a callback.
/// - A process is ended by a fault in its own code, not in a callback: as in
///   every N-API embedding, a callback that traps is reported and JavaScript
///   goes on with `undefined`. `napi_fatal_error` ends the process from a
///   callback, too, except on host JS, where it ends only the callback.
#[derive(Clone, Debug)]
pub struct NapiExtension {
    hooks: NapiRuntimeHooks,
}

impl NapiExtension {
    /// An extension whose instances belong to `context`.
    pub fn new(context: NapiCtx) -> Self {
        Self {
            hooks: context.runtime_hooks(),
        }
    }

    /// The extension of one command, whose instances belong to `context`. It
    /// asks the command's runtime, through `scope`, for what N-API needs
    /// beyond one instance:
    ///
    /// - engines of the command's own, which charge guest memory to the
    ///   context's budget;
    /// - a call when the command is killed, which stops the context's
    ///   JavaScript for good;
    /// - guest threads with [`GUEST_STACK_BYTES`] of stack.
    ///
    /// Make the context per command, or keep one to read its budget and stop
    /// it from outside: every command it is given to draws on it.
    pub fn for_command(context: NapiCtx, scope: &mut CommandScope) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let budget = context.budget();
            scope.configure_engines(BUDGETED_ENGINES, move |engine| {
                if !engine.is_sys() {
                    return Err("N-API memory budgets require a native sys compiler backend".into());
                }
                engine
                    .as_sys_mut()
                    .set_tunables(crate::budgeted_tunables(budget.clone()));
                Ok(())
            });
        }
        let control = context.runtime_control();
        scope.on_kill(move || control.terminate_all());
        scope.guest_stack_size(GUEST_STACK_BYTES);
        Self::new(context)
    }

    /// An extension over hooks that already exist, such as the managed ones
    /// [`NapiCtxBuilder::build_managed_imports`] returns.
    ///
    /// [`NapiCtxBuilder::build_managed_imports`]: crate::NapiCtxBuilder::build_managed_imports
    pub fn from_hooks(hooks: NapiRuntimeHooks) -> Self {
        Self { hooks }
    }

    /// The hooks this registers; their context is the application's.
    pub fn hooks(&self) -> &NapiRuntimeHooks {
        &self.hooks
    }

    /// Adds what `module` imports of this extension's functions to `imports`.
    fn add_imports(
        &self,
        module: &Module,
        store: &mut StoreMut<'_>,
        imports: &mut Imports,
    ) -> Result<NapiInstantiationState, RuntimeError> {
        let state = self
            .hooks
            .add_imports(module, store, imports)
            .map_err(runtime_error)?;
        // The `env` functions are declared for every module, so they are also
        // provided to one that links libuv's host functions without N-API.
        if !state.has_session()
            && module.imports().any(|import| {
                import.module() == "env" && NapiCtx::provides_import("env", import.name())
            })
        {
            crate::guest::napi::register_env_imports(store, imports);
        }
        Ok(state)
    }
}

impl From<NapiRuntimeHooks> for NapiExtension {
    fn from(hooks: NapiRuntimeHooks) -> Self {
        Self::from_hooks(hooks)
    }
}

impl InstanceExtension for NapiExtension {
    fn provides_import(&self, namespace: &str, name: &str) -> bool {
        NapiCtx::provides_import(namespace, name)
    }

    fn prepare_imports(
        &self,
        module: &Module,
        store: &mut StoreMut<'_>,
        context: &Arc<dyn InstanceContext>,
        imports: &mut Imports,
    ) -> Result<Option<Box<dyn InstanceAttachment>>, RuntimeError> {
        let state = self.add_imports(module, store, imports)?;
        if !state.has_session() {
            return Ok(None);
        }
        Ok(Some(Box::new(Attachment {
            hooks: self.hooks.clone(),
            state,
            context: Arc::clone(context),
        })))
    }
}

/// The N-API half of one instance, from its imports to its end.
struct Attachment {
    hooks: NapiRuntimeHooks,
    state: NapiInstantiationState,
    /// The instance's runtime, which knows how far it lets the memory grow.
    context: Arc<dyn InstanceContext>,
}

impl InstanceAttachment for Attachment {
    fn configure(
        &mut self,
        module: &Module,
        store: &mut StoreMut<'_>,
        instance: &Instance,
        memory: &Memory,
    ) -> Result<(), RuntimeError> {
        // The guest heap claims pages of the guest's memory with the host's
        // own `memory.grow`, which the limit of the guest's ABI does not see:
        // WASIX v1 keeps the top of the address space for itself.
        let memory_limit = self.context.memory_limit(store);
        self.hooks
            .configure_instance_within(
                module,
                store,
                instance,
                Some(memory),
                self.state.clone(),
                memory_limit,
            )
            .map_err(runtime_error)
    }

    fn deactivate(&mut self, store: &mut StoreMut<'_>) {
        self.state.release_envs(store);
    }
}

fn runtime_error(error: anyhow::Error) -> RuntimeError {
    match error.downcast::<RuntimeError>() {
        Ok(error) => error,
        Err(error) => RuntimeError::new(format!("{error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmer_engine::{AsStoreMut, Extern, MemoryType, Pages, Store};

    #[test]
    fn asks_the_commands_runtime_for_engines_a_kill_and_stack() {
        use wasmer_engine::sys::{Cranelift, EngineBuilder};

        let context = NapiCtx::default();
        let mut scope = CommandScope::new();
        let _extension = NapiExtension::for_command(context.clone(), &mut scope);
        let requests = scope.into_requests();
        assert_eq!(requests.guest_stack_size, Some(GUEST_STACK_BYTES));

        // The command's engines create guest memory through the budget.
        let [change] = &requests.engines[..] else {
            panic!("one change to the command's engines");
        };
        assert_eq!(change.fingerprint(), BUDGETED_ENGINES);
        let mut engine: wasmer_engine::Engine =
            EngineBuilder::new(Cranelift::default()).engine().into();
        change.apply(&mut engine).expect("a native engine");
        let mut store = Store::new(engine);
        let pages = MemoryType::new(3, Some(3), false).unwrap();
        let memory = wasmer_engine::Memory::new(&mut store, pages).expect("budgeted memory");
        assert_eq!(
            context.budget().snapshot().wasm_linear,
            3 * wasmer_engine::WASM_PAGE_SIZE as u64
        );
        drop((memory, store));

        // A kill stops the context for good.
        let [kill] = &requests.kills[..] else {
            panic!("one call on kill");
        };
        assert!(!context.host_stopped());
        kill();
        assert!(context.host_stopped());
    }

    #[test]
    fn declares_exactly_the_imports_it_provides() {
        let extension = NapiExtension::new(NapiCtx::default());
        let provides =
            |namespace, name| InstanceExtension::provides_import(&extension, namespace, name);
        assert!(provides("napi", "napi_get_undefined"));
        assert!(!provides("napi", "napi_function_of_the_future"));
        assert!(provides(
            "napi_extension_wasmer_v0",
            "unofficial_napi_create_env"
        ));
        assert!(!provides("napi_extension_wasmer_v1", "anything"));
        assert!(provides("env", "uv_cpu_info"));
        assert!(!provides("env", "memory"));
        assert!(!provides("wasi_snapshot_preview1", "fd_write"));
    }

    #[test]
    fn an_unknown_import_is_refused_by_name() {
        for (namespace, name) in [
            ("napi", "napi_function_of_the_future"),
            ("napi_extension_wasmer_v0", "unofficial_napi_of_the_future"),
            ("napi_extension_wasmer_v1", "unofficial_napi_create_env"),
        ] {
            let mut store = Store::default();
            let module = Module::new(
                &store,
                format!(
                    r#"(module
                        (import "napi" "napi_get_undefined" (func (param i32 i32) (result i32)))
                        (import "{namespace}" "{name}" (func))
                        (memory (export "memory") 1))"#
                ),
            )
            .expect("module compiles");
            let mut imports = Imports::new();
            let added = NapiExtension::new(NapiCtx::default()).add_imports(
                &module,
                &mut store.as_store_mut(),
                &mut imports,
            );
            let error = match added {
                Err(error) => error.message(),
                Ok(_) => wasmer_engine::Instance::new(&mut store, &module, &imports)
                    .expect_err("the module must not link")
                    .to_string(),
            };
            assert!(error.contains(namespace) && error.contains(name), "{error}");
        }
    }

    #[test]
    fn a_module_without_napi_still_gets_the_env_functions_it_imports() {
        let mut store = Store::default();
        let module = Module::new(
            &store,
            r#"(module
                (import "env" "uv_get_free_memory" (func (result i64)))
                (memory (export "memory") 1))"#,
        )
        .expect("module compiles");
        let extension = NapiExtension::new(NapiCtx::default());
        let mut imports = Imports::new();
        let state = extension
            .add_imports(&module, &mut store.as_store_mut(), &mut imports)
            .expect("imports can be prepared");
        assert!(!state.has_session(), "nothing to configure without N-API");
        assert!(imports.get_export("env", "uv_get_free_memory").is_some());
        wasmer_engine::Instance::new(&mut store, &module, &imports).expect("the module links");
    }

    #[test]
    fn add_imports_reuses_the_runtime_memory() {
        let mut store = Store::default();
        let module = Module::new(
            &store,
            r#"(module
                (import "env" "memory" (memory 1 1))
                (import "napi" "napi_get_undefined"
                    (func (param i32 i32) (result i32)))
            )"#,
        )
        .expect("module compiles");
        let memory =
            wasmer_engine::Memory::new(&mut store, MemoryType::new(1, Some(1), false).unwrap())
                .expect("the runtime's memory can be created");
        memory
            .view(&store)
            .write(32, &[1, 2, 3, 4])
            .expect("marker can be written");
        let mut imports = Imports::new();
        imports.define("env", "memory", memory);

        let hooks = NapiCtx::default().runtime_hooks();
        let state = hooks
            .add_imports(&module, &mut store.as_store_mut(), &mut imports)
            .expect("N-API imports can be prepared");
        assert!(state.has_session());

        let Some(Extern::Memory(prepared_memory)) = imports.get_export("env", "memory") else {
            panic!("prepared imports must contain env.memory");
        };
        let mut marker = [0; 4];
        prepared_memory
            .view(&store)
            .read(32, &mut marker)
            .expect("marker can be read through prepared memory");
        assert_eq!(marker, [1, 2, 3, 4]);
        assert_eq!(
            imports
                .iter()
                .filter(|(namespace, name, _)| *namespace == "env" && *name == "memory")
                .count(),
            1
        );
    }
}
