# Pico RAM: the stack, the heap, and the buffers between them

The RP2040 has 264 KB of SRAM. Every static the firmware declares comes out of
it, and the stack gets whatever is left. Nothing checks that the stack fits:
an overflow runs silently into the persist region and the RTT log buffer below
it. This document records how the RAM is spent, the one overflow that has
happened and how it was found, and what is still open.

Written after the December 2026 incident below. Numbers are from the release
builds at `115ff8a`.

## Layout

From low addresses to high (cortex-m-rt's default `memory.x` placement):

| Region | What's in it |
| --- | --- |
| `.data` / `.bss` | Statics: task pools (each task's future), the 32 KB heap, the 16 KB HTTP receive buffer, the `/health` body buffer |
| `.uninit` | The persist region (`persist.rs`, ~760 B), then the 4 KB defmt RTT buffer |
| stack | From `_stack_end` up to the top of RAM, growing **down** towards `.uninit` |

So the first things an overflow destroys are the RTT buffer (the logs you would
use to debug it) and then the persist region (the breadcrumbs that would record
it). That is why it is silent.

### Stack available per build

| Build | Before `115ff8a` | After |
| --- | --- | --- |
| LCD (`ui-lcd`) | 116,576 B | 164,024 B |
| TFT (`ui-tft-basic`) | 59,568 B | 107,008 B |
| Sharp (`ui-sharp-basic`) | 45,216 B | 92,664 B |

The graphical builds have less because their display task holds a frame
buffer (two, for the TFT's dirty-checking) in its static pool.

### What uses the stack

Measured with the procedure in the appendix. The largest frames:

- **Boot only:** the main task's first poll (25.6 KB Sharp, 20.8 KB TFT, 7.3 KB
  LCD) and spawning the display task (24.0 KB Sharp, 19.7 KB TFT). Both build a
  large future on the stack before moving it into its static pool. They run
  once, and they dominate the high-water mark: the Sharp unit reports about
  42.8 KB never used out of 92.7 KB, and most of the ~50 KB used is these.
- **Per request to `/health` or `/metrics`:** at most 6.7 KB.
- **Sharp flush:** 12.8 KB.

`pico_stack_free_min_bytes` (on `/metrics`, and `stack_free_min_bytes` on
`/health`) reports the headroom live: cortex-m-rt's `paint-stack` fills the
stack before `main`, and the firmware counts the paint never scrubbed off. It
only falls when a deeper call path runs, so check it after a firmware change.

## The incident: `/health` rebooted the Sharp panel

**Symptom.** After a reflash, the Sharp panel rebooted roughly every 14 s, but
only while something was polling it. Every `/health` response showed the
persist region all zeros: `magic_valid: false`, `reset_count: 0`, watchdog
heartbeat 0 even at 100+ s of uptime. That combination is impossible from the
code: `init_at_boot` always writes the magic and increments `reset_count`.
Something was overwriting that RAM with zeros after boot.

**Cause.** Serving a request with picoserve 0.19 needed a **55,084-byte** stack
frame. The handlers returned their bodies by value (`Json(Snapshot)`, a 2 KB
`heapless::String` for metrics), so the bodies lived in the handler futures,
and rustc copied those futures through the stack at each layer of picoserve's
routing. The Sharp build had 45 KB of stack. Each request overflowed it, zeroed
the RTT buffer and persist region, and wedged the firmware until the 8 s
watchdog reset it.

The panels had run older firmware, without the `/metrics` route, for about
51 days, which is why this only surfaced on the reflash. The TFT build was
also exposed: about 4.5 KB of margin, before any other call depth.

**Confirmation.** With the Sharp panel on the debugger: idle for 30 s with no
problem, then one `/metrics` request. It answered (200), then went silent. It
stopped answering even the debug probe, and rebooted about 8 s later.

**Fix (`115ff8a`).**

1. picoserve 0.19 → 0.21, which shrank the web task's pool from 59 KB to 20 KB
   but still needed 36 KB + 32 KB frames per request.
2. The handlers render into one static buffer (`BODY` in `health.rs`, sized
   for the worst-case `/health` JSON, which `persist_data::tests` asserts) and
   return a lock guard on it, so the body never enters a future. Per-request
   frames dropped to 6.7 KB.
3. `pico_stack_free_min_bytes`, above.

**Lessons.**

- Polling a panel that is crashing can be what crashes it. Here the diagnostic
  `curl`s were the trigger; the reboot loop stopped as soon as they did.
- An all-zero persist region on a running panel means memory corruption, not
  a cold boot.
- The pico-core tests behind its `serde` feature (the `/health` JSON shape)
  had never run in `build-and-test.sh`. They do now.

### Options considered and not taken

- **`flip-link`** (moves the stack below the statics so an overflow faults
  immediately). It turns silent corruption into a lockup and watchdog reset,
  though that still logs as a plain watchdog reset, since the fault handler
  has no stack to run on. Not adopted because it adds a tool every builder and
  CI has to install. Easy to add later.
- **A build-time check of the largest stack frame.** Rejected as brittle: it
  parses `llvm-objdump` output and sees single frames, not call depth, so it can
  pass while a chain of medium frames still overflows. The runtime metric
  measures real depth instead. The measurement itself is still useful by hand
  (appendix).
- **Writing our own HTTP responder** instead of picoserve: rejected; not
  something we want to maintain.

## The heap

`HEAP_SIZE` is 32 KB (`main.rs`). It arrived with `ebcdb74` (April 2026), when
the Pico spoke TLS to Anova's cloud itself. That design is gone; the size was
never revisited.

The heap is still in use:

- `serde_json` parses server responses into the API crate's types, which use
  `String`/`Vec`: `OvenStatus`, `CurrentCook` (with its stages), the recipe
  summaries.
- Each poll's snapshot is shared through an `Arc`. Views hold `String`s, and
  URLs are built with `format!`.

At idle all three panels show about 1.5 KB in use (31.2 KB free). That is
**not** the peak. `pico_free_heap_bytes` is sampled at each watchdog feed
(every 2 s) and misses the transient while a response is parsed; the peak
tracker in `heap_monitor_task` only exists in `verbose-logs` builds. Running
out of heap panics, so don't shrink it on the idle figure.

**Open:** record the minimum free heap ever reached (a wrapper around the
allocator, or sample it after each parse) and publish it as
`pico_heap_free_min_bytes`. Run it through a few real cooks, including a long
multi-stage recipe, then resize the heap with margin. Only worth doing if
something needs the RAM; after `115ff8a` nothing does.

## The HTTP receive buffer

`HTTP_RX_BUF_LEN` is 16 KB (`api.rs`), shared by every request the panel makes
to the server. A response larger than that fails to read, and the caller keeps
its previous data.

- **`GET /api/recipes` outgrew it** at 15 recipes (17 KB, stages included). A
  panel that had already loaded the list kept working; one that rebooted came
  up with no recipes, so turning the knob on the idle screen did nothing.
  Fixed in `fb59ba7`: the panel asks for `?view=summary` (id, title, stage
  count, source), 1.5 KB for the same list.
- **`GET /api/current-cook` is the next candidate.** It carries the full stage
  list, at roughly 250 B per stage, so a recipe of about 60 stages would hit
  the same wall. Not a practical concern today.
- A fetch that keeps failing is only visible in the defmt log. Showing it on
  the panel, or counting it in `/metrics`, would have made the recipe problem
  obvious.

## The `/health` server: one connection at a time

`WEB_TASK_POOL_SIZE` is 1, by design: one in-flight connection, and the rest
queue at TCP accept. This was not changed by `115ff8a`; the static `BODY`
buffer is safe to share because there is only one task.

**Back-to-back requests are sometimes refused.** After each response the
single socket has to finish closing before it listens again, and a SYN in that
window is refused immediately (`curl` reports `000` in about 3 ms). Measured
with ~50 requests fired back to back: the TFT panel refused about a third,
clustered in under a second; the Sharp one; the LCD none. No panel rebooted.
Some requests also took 1 s instead of ~20 ms.

The TFT is probably worst because its redraws block the executor on SPI for up
to ~40 ms, which delays the network task getting the socket listening again.
That is unmeasured. A scrape every 30 s, or an occasional `curl`, would almost
never land in the window.

**If it ever shows up as `up` dropping to 0:** raise the pool to 2, so one
socket listens while the other closes. Cost: a second task slot (about 5.7 KB)
plus a second `BODY` buffer (6 KB), because the shared buffer would otherwise
serialize the two tasks; a slow client can hold its lock for up to picoserve's
1 s write timeout. That fixes the refusals but **not** the up-to-40 ms delay,
which would take moving the TFT to DMA SPI (`docs/pico-display-dma.md`).

## Unrelated: the TFT panel going blank

Seen during the same session, and not a firmware fault. First the panel froze
with its bottom half showing part of the top half; later, after a reflash, it
was lit but showed only black, while the firmware ran normally (`/health`
healthy, display heartbeat ticking, knob brightening the backlight). A black,
lit ST7789 is a controller that never accepted its init commands, so it was
either a data line (GP16–GP20) or the panel itself. A power cycle fixed it. No
TFT display code had changed since September. If it recurs, reseat those five
wires before suspecting the firmware.

## Appendix: measuring stack frames

Large frames on `thumbv6m` are allocated with a literal-pool load and `add sp,
rN`, so `llvm-objdump` alone doesn't show their size. This reads the literal
for each one out of the ELF:

```sh
#!/bin/bash
# usage: frames.sh <elf> — stack available and the largest frames
E=$1; D=$(dirname $(ls ~/.rustup/toolchains/*/lib/rustlib/*/bin/llvm-nm | head -1))
se=$($D/llvm-nm $E | awk '/ _stack_end$/{print $1}')
echo "stack available: $(( 0x20042000 - 0x$se ))"
$D/llvm-objdump -d --no-show-raw-insn --demangle $E > $E.dis
python3 -I - $E $E.dis <<'PY'
import sys, struct, re
elf = open(sys.argv[1], 'rb').read()
shoff = struct.unpack_from('<I', elf, 0x20)[0]
shentsize, shnum = struct.unpack_from('<HH', elf, 0x2e)
secs = [struct.unpack_from('<IIIIII', elf, shoff + i * shentsize) for i in range(shnum)]
def rd(a):
    for _, typ, _, addr, off, size in secs:
        if typ == 1 and addr <= a < addr + size:
            return struct.unpack_from('<i', elf, off + a - addr)[0]
fn, rec, out = None, {}, []
for l in open(sys.argv[2]):
    m = re.match(r'^[0-9a-f]+ <(.*)>:$', l)
    if m: fn, rec = m.group(1), {}; continue
    m = re.search(r'ldr\s+(r\d+), \[pc, #0x[0-9a-f]+\]\s+@ 0x([0-9a-f]+)', l)
    if m: rec[m.group(1)] = int(m.group(2), 16)
    m = re.search(r'add\s+sp, (r\d+)', l)
    if m and m.group(1) in rec:
        v = rd(rec[m.group(1)])
        if v and v < 0: out.append((-v, fn))
for v, f in sorted(out, reverse=True)[:5]: print(' ', v, f[:110])
PY
```

Build each panel into its own target directory so they don't overwrite each
other:

```sh
cd crates/anova-oven-pico
cargo build --release --no-default-features --features ui-sharp-basic \
  --target-dir /tmp/t-sharp
frames.sh /tmp/t-sharp/thumbv6m-none-eabi/release/anova-oven-pico
```

This sees single frames only, not call depth; the runtime metric is the real
answer. `0x20042000` is the top of RAM (`memory.x`: 264 K from `0x20000000`).
