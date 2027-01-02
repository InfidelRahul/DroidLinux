# Concurrency, Resource Management and Performance

Performance matters, but correctness and bounded resource use come first.

## Ownership and concurrency

- Prefer a single owner/event loop for mutable protocol or compositor state.
- Use message passing for cross-thread ownership transfer where practical.
- Use `Mutex`/`RwLock` only when shared access is genuinely required; document lock ordering.
- Never block while holding a lock if the operation can wait on I/O, a child process, a callback or a GPU fence.
- Avoid lock re-entry through JNI callbacks.
- Avoid global mutable state where explicit session ownership is possible.
- Use atomics only with a documented memory-ordering argument. `SeqCst` is not a substitute for a design.
- Define shutdown order: stop accepting work, signal cancellation, drain/close queues, join workers, release native resources.

## Bounded resources

Every externally triggerable resource needs a limit:
- clients and protocol objects;
- message and clipboard payload sizes;
- queued bytes and pending FD count;
- worker threads and task queues;
- open files and mappings;
- process count and restart attempts;
- logs and diagnostic buffers;
- extraction size, file count and nesting depth.

On limit exhaustion, fail predictably and release resources.

## Async versus threads

- Do not introduce async solely because networking exists.
- Use the event model already present in the crate unless there is a demonstrated reason to change it.
- If using async, never block an executor thread with synchronous process waits or filesystem work.
- If using threads, name them, bound their number, provide cancellation and join them.
- Avoid detached threads for session-owned work.
- Keep signal handling separate from ordinary worker logic.

## Performance workflow

1. Define the user-visible bottleneck.
2. Measure on the target device/host with a repeatable workload.
3. Record baseline, warm/cold state, resolution, refresh rate, power mode and thermal state.
4. Profile CPU, allocations, context switches, memory, GPU, frame pacing and I/O as applicable.
5. Change one bottleneck at a time.
6. Re-measure and report variance.
7. Keep a regression benchmark for critical paths.

Do not optimize based on intuition alone. Do not add unsafe code for performance without benchmark evidence and a soundness review.

## Desktop performance

- Keep frame scheduling and presentation synchronized with the actual output.
- Avoid full-screen redraws for small changes where the rendering architecture supports damage tracking.
- Avoid unnecessary texture uploads and CPU/GPU copies.
- Keep animation and blur budgets adaptive to thermal and GPU capability.
- Avoid blocking input dispatch on rendering or guest I/O.
- Prioritize responsiveness and frame pacing over peak benchmark throughput.
- Gracefully degrade visual effects before breaking input or window management.

## Android-specific resource pressure

- Treat process death, memory pressure, service restart and thermal throttling as normal.
- Persist only durable state; reconstruct transient surfaces and connections.
- Avoid relying on hidden vendor game-mode behavior.
- Do not spoof game identity or manipulate unrelated application classifications.
- Make user-visible runtime state and recovery behavior clear.
