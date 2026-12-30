# V8 heap limits

Every environment has a V8 isolate with a heap of its own. V8 ends the process
when a heap is full, so the native V8 backend stops an environment that reaches
its limit. That works for ordinary growth, but is
[no guarantee](#what-the-limit-does-not-guarantee).

## The limit of an environment

It applies to every environment, with or without a memory budget, and counts
V8's old generation. `ArrayBuffer` contents live in guest memory and do not
count.

| | Limit |
| --- | --- |
| The embedder sets none, the guest asks for none | V8's: 1400 MiB, or half of the memory the guest reports when it creates the environment |
| The guest asks for a size (`max_old_generation_size_in_bytes`, `--max-old-space-size`) | That size |
| `NapiCtxBuilder::isolate_heap_bytes(n)`, `wasmer run --napi-heap-limit n` | `n`, or what the guest asks for if that is less |
| Always | At most `budget::MAX_ISOLATE_HEAP`, 2.5 GiB |

Edge.js reports the memory WASIX gives it, 1 GiB, so its main thread and each
worker get 512 MiB. A program that needs more, such as a large build, needs
the option.

At its limit an environment first borrows headroom, up to about 1 GiB, so that
V8 can collect and finish the allocation under way. If it then uses no more than
its limit, it goes on. Otherwise it:

- prints `[napi] JavaScript heap out of memory: ...` to the host's standard
  error;
- has its JavaScript terminated for good. Most N-API calls then return
  `napi_pending_exception`, also some that run no JavaScript. Those that release
  things, and those that need little or no memory, go on working. The guest
  decides how to exit. Edge.js exits with status 1, or ends the worker;
- leaves the other environments of the program, and other programs, running.

A memory budget (`total_memory_bytes`, an accountant) works as before: the heap
starts at 64 MiB, grows in charged steps, and a refusal by the budget stops all
JavaScript of the context. Growth now also ends at the limit above.

Without a budget nothing looks at the heap between collections. One large
object, up to 1 GiB, can therefore exceed the limit until the next collection.

The host-JavaScript backend has no such limits; the host's engine decides.

## What the limit does not guarantee

V8 acts on the stop at its next check, not at once, and the headroom is
finite. An operation that needs more than what is left of it before that
check can still make V8 end the process, with every environment in it. The
limit therefore contains programs that use too much memory. It is not a
security boundary: run programs that do not trust each other in separate
processes.
