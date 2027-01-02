# Wayland, Unix IPC and Protocol Engineering

DroidLinux bridges real Linux desktop clients to host presentation and input facilities. Protocol correctness and IPC security are first-class runtime concerns.

## Protocol implementation

- Use official protocol XML/specifications as the source of truth. Do not infer wire behavior from a client that happens to work.
- Track interface version and supported requests/events per global.
- Advertise only globals and versions that are actually implemented.
- Validate object IDs, opcodes, message lengths, array lengths, string termination, alignment and protocol state.
- Reject malformed messages cleanly; do not panic on client-controlled bytes.
- Enforce object lifetime and destructor semantics.
- Implement configure/ack sequences, serials, roles and buffer release semantics correctly.
- Do not claim full Wayland compatibility based only on registry advertisement or a single test client.
- Maintain conformance tests for every supported protocol subset.

## Wire framing

- Treat Unix socket input as an arbitrary byte stream: messages may be partial or coalesced.
- Bound frame size and queued bytes.
- Handle EOF, EINTR, EAGAIN, short reads/writes and peer disconnects.
- Validate ancillary data and associate SCM_RIGHTS descriptors with the correct message.
- Close every received FD on all error paths.
- Apply `CLOEXEC` and explicit ownership transfer.
- Reject unexpected ancillary messages and descriptor counts.
- Never assume one `recvmsg` equals one complete Wayland message.

## Peer security

- Use `SO_PEERCRED` or equivalent where available, but understand what it proves on each host.
- Check socket directory permissions and ownership.
- Use private runtime directories with restrictive permissions.
- Do not expose privileged host sockets to guest clients.
- Authenticate or constrain clients according to the actual threat model.
- Prevent socket path symlink attacks and stale socket reuse.

## Clipboard and data offers

- Model source, offer, selection, MIME type, serial and transfer lifecycle explicitly.
- Bound MIME count, payload size, transfer duration and concurrent transfers.
- Handle empty selection, cancellation, client exit, broken pipe and session restart.
- Avoid unbounded thread-per-transfer designs. Prefer bounded workers or nonblocking event-driven transfer.
- Do not log clipboard contents.
- Prevent clipboard echo loops between Android and guest.
- Reset deduplication/session state when the compositor or guest restarts.
- Test both directions, large payloads, multiple clients, malformed MIME data, interrupted transfers and stale selections.

## FD-backed buffers

- Validate FD type, size, offset, stride, format, modifier and plane metadata.
- Check arithmetic overflow before mapping or reading.
- Keep buffer lifetime tied to protocol object lifetime.
- Do not release a buffer while the compositor/GPU still uses it.
- Distinguish SHM buffers from DMA-BUF and synchronization primitives.
- Do not advertise explicit sync or DMA-BUF capabilities unless the implementation can honor them end-to-end.

## Test strategy

- Build protocol-level tests with raw wire messages and FD passing.
- Include malformed, truncated, oversized and out-of-order messages.
- Test multiple clients and client disconnect at every transfer phase.
- Add tests for clipboard, data offers, seat input, output changes and surface lifecycle.
- Use real client applications for compatibility tests, not only a hand-built protocol smoke test.
