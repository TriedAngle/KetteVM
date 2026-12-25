use mark_sweep::{MarkSweep, MarkSweepConfig};
use std::{path::PathBuf, sync::Once};
use vm::{Convert, DefaultInterpreter, JSRuntime, KetteRuntime, VM, VmCore, vm_ffi, vm_std};

static CHDIR_ONCE: Once = Once::new();

fn ensure_workspace_cwd() {
    CHDIR_ONCE.call_once(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();
        std::env::set_current_dir(root).expect("chdir workspace root");
    });
}

fn kette_vm() -> VM {
    ensure_workspace_cwd();
    let vm = VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
        .expect("heap")
        .add::<VmCore>()
        .expect("vm core")
        .with(vm_std::install)
        .expect("vm std")
        .add::<vm_ffi::FfiState>()
        .expect("vm ffi")
        .add::<JSRuntime>()
        .expect("js runtime")
        .add::<KetteRuntime>()
        .expect("kette runtime");
    vm.arm_gc_stress();
    vm
}

fn eval_kette_i64(script: &str) -> i64 {
    let vm = kette_vm();
    let mut thread = vm.attach();
    let boot = format!("KetteTools.evalFile(\"kette/std/startup.ktt\")\n{}", script);
    let result = thread.eval_file_with::<KetteRuntime, i64>(&boot, |_, heap, _, _, value| {
        value
            .get(heap)
            .to_i64()
            .expect("script must return an integer")
    });
    let value = match result {
        Ok(v) => v,
        Err(err) => {
            let detail = thread
                .take_pending_exception_with(|vm, heap, state, scope, ex| {
                    let s = Convert::to_string(vm, heap, state, scope, ex).ok()?;
                    let rooted = scope.handle(s);
                    let str_ref = vm::StringRef::try_from(heap, rooted.get(heap))?;
                    Some(str_ref.to_rust_string(heap))
                })
                .flatten();
            vm.note_shutdown();
            panic!("kette script failed: {err:?} ({detail:?})");
        }
    };
    vm.note_shutdown();
    value
}

#[test]
fn mutex_stress_platform_and_virtual_no_lost_wakeups() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread }
        use std.sync { Mutex }
        use std.collections.pool { ThreadPool }

        let lock = Mutex.new()
        let counter = 0
        let rounds = 4000

        let pool = ThreadPool.newWithSize(4)
        let workers = []
        let i = 0
        while i < 8 {
            workers.push(pool.spawn({
                let j = 0
                while j < rounds {
                    lock.lock()
                    counter = counter + 1
                    lock.unlock()
                    j = j + 1
                }
            }))
            i = i + 1
        }

        let platform = []
        let p = 0
        while p < 2 {
            let t = Thread.newPlatform("plat-" + p, {
                let j = 0
                while j < rounds {
                    lock.lock()
                    counter = counter + 1
                    lock.unlock()
                    j = j + 1
                }
            })
            t.start()
            platform.push(t)
            p = p + 1
        }

        workers.forEach(|w| { w.join() })
        platform.forEach(|t| { t.join() })
        pool.shutdown()
        counter
        "#,
    );
    assert_eq!(result, 10 * 4000);
}

#[test]
fn virtual_mailbox_after_and_sleep_do_not_pin_single_carrier() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread }
        use std.collections.pool { ThreadPool }

        // Single carrier thread: if `receive ... after` or `sleep` pinned the OS thread,
        // 5 x 150ms waits would serialize to >= 750ms and starve the fast actor.
        let pool = ThreadPool.newWithSize(1)
        let start = Thread.nanoTime()

        let sleepers = []
        let i = 0
        while i < 5 {
            sleepers.push(pool.spawn({
                receive {
                    (:never,) => 0
                    after 120.ms => 1
                }
            }))
            i = i + 1
        }
        sleepers.push(pool.spawn({
            Thread.sleep(120.ms)
            1
        }))

        let fast_done = 0
        let fast = pool.spawn({
            fast_done = 1
        })
        fast.join()
        let fast_ms = (Thread.nanoTime() - start) / 1000000

        sleepers.forEach(|t| { t.join() })
        let total_ms = (Thread.nanoTime() - start) / 1000000
        pool.shutdown()

        if fast_done == 1 and fast_ms < 100 and total_ms < 500 { 1 } else { 0 }
        "#,
    );
    assert_eq!(result, 1);
}

#[test]
fn monitor_and_join_semantics_on_normal_exception_and_dead_threads() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread }
        use std.collections.pool { ThreadPool }

        let pool = ThreadPool.newWithSize(2)
        let score = 0

        // 1. Normal exit monitor
        let t1 = pool.spawn({
            Thread.sleep(10.ms)
            42
        })
        let r1 = t1.monitor()
        let ok1 = receive {
            (:down, ^r1, who, :normal) if who == t1 => 1
            after 1.s => 0
        }
        score = score + ok1
        if t1.exitReason() == :normal { score = score + 1 }

        // 2. Crash exit monitor + multiple joiners both see the exception
        let t2 = pool.spawn({
            Thread.sleep(10.ms)
            signal "boom"
        })
        let r2 = t2.monitor()
        let ok2 = receive {
            (:down, ^r2, who, (:exception, msg)) if who == t2 and msg == "boom" => 1
            after 1.s => 0
        }
        score = score + ok2

        let caught1 = 0
        try t2.join() catch { "boom" => caught1 = 1 }
        let caught2 = 0
        try t2.join() catch { "boom" => caught2 = 1 }
        score = score + caught1 + caught2

        // 3. Monitoring an already-terminated thread immediately sends :down
        let r3 = t1.monitor()
        let ok3 = receive {
            (:down, ^r3, who, :normal) if who == t1 => 1
            after 1.s => 0
        }
        score = score + ok3

        // 4. Demonitor suppresses :down
        let t4 = pool.spawn({ Thread.sleep(30.ms) })
        let r4 = t4.monitor()
        t4.demonitor(r4)
        t4.join()
        let ok4 = receive {
            (:down, ^r4, _, _) => 0
            after 20.ms => 1
        }
        score = score + ok4

        pool.shutdown()
        score
        "#,
    );
    assert_eq!(result, 7);
}

#[test]
fn wake_port_close_cancels_parked_virtual_threads_and_notifies_monitors() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread }
        use std.sync { Mutex }
        use std.collections.pool { ThreadPool }

        let pool = ThreadPool.newWithSize(2)
        let lock = Mutex.new()
        lock.lock()

        let t_recv = pool.spawn({
            receive { (:never,) => 0 }
        })
        let t_lock = pool.spawn({
            lock.lock()
            lock.unlock()
        })
        let t_sleep = pool.spawn({
            Thread.sleep(60.s)
        })

        let r_recv = t_recv.monitor()
        let r_lock = t_lock.monitor()
        let r_sleep = t_sleep.monitor()

        Thread.sleep(25.ms)
        pool.shutdown()
        lock.unlock()

        let ok_recv = receive {
            (:down, ^r_recv, _, :cancelled) => 1
            after 1.s => 0
        }
        let ok_lock = receive {
            (:down, ^r_lock, _, :cancelled) => 1
            after 1.s => 0
        }
        let ok_sleep = receive {
            (:down, ^r_sleep, _, :cancelled) => 1
            after 1.s => 0
        }

        // Joining cancelled threads must return promptly, never hang.
        t_recv.join()
        t_lock.join()
        t_sleep.join()

        ok_recv + ok_lock + ok_sleep
        "#,
    );
    assert_eq!(result, 3);
}

#[test]
fn condition_and_recursive_mutex_timed_waits() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread }
        use std.sync { Mutex, RecursiveMutex, Condition }
        use std.collections.pool { ThreadPool }

        let pool = ThreadPool.newWithSize(2)
        let score = 0

        // RecursiveMutex reentrancy + non-owner unlock check
        let rm = RecursiveMutex.new()
        rm.lock()
        rm.lock()
        let other_failed = 0
        let checker = pool.spawn({
            try rm.unlock() catch {
                _ => other_failed = 1
            }
            if !rm.tryLock(10.ms) {
                other_failed = other_failed + 1
            }
        })
        checker.join()
        rm.unlock()
        rm.unlock()
        if other_failed == 2 { score = score + 1 }

        // Condition await + signal across virtual and platform threads
        let lock = Mutex.new()
        let cond = Condition.new()
        let ready = false
        let waiter = pool.spawn({
            lock.lock()
            while !ready {
                cond.await(lock)
            }
            lock.unlock()
            1
        })
        Thread.sleep(15.ms)
        lock.lock()
        ready = true
        cond.signal()
        lock.unlock()
        waiter.join()
        score = score + 1

        // Condition await timeout on virtual thread (Duration + bare ns fast path)
        let timed_out = 0
        let t = pool.spawn({
            lock.lock()
            let signalled = cond.await(lock, 15.ms)
            let signalled2 = cond.await(lock, 500000)
            lock.unlock()
            if !signalled and !signalled2 { timed_out = 1 }
        })
        t.join()
        score = score + timed_out

        pool.shutdown()
        score
        "#,
    );
    assert_eq!(result, 3);
}

#[test]
fn multiple_custom_schedulers_and_raw_threads_interoperate() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread, WakePort }
        use std.collections.pool { ThreadPool }

        let pool_a = ThreadPool.newWithSize(2)

        // Custom single-thread scheduler using WakePort directly.
        let custom_port = WakePort.new()
        let custom_carrier = Thread.newPlatform("custom-sched", {
            while true {
                let t = custom_port.take()
                if t == null {
                    break
                }
                if t.mount() == :yielded {
                    custom_port.push(t)
                }
            }
        })
        custom_carrier.start()

        let echo = Thread.newVirtual("echo", {
            receive {
                (:ping, ref, from, val) => from.send((:pong, ref, val * 2))
            }
        }, custom_port)
        echo.start()
        custom_port.push(echo)

        let reply = 0
        let caller = pool_a.spawn({
            let me = Thread.current()
            let ref = echo.monitor()
            echo.send((:ping, ref, me, 21))
            reply = receive {
                (:pong, ^ref, v) => v
                after 1.s => -1
            }
        })
        caller.join()
        echo.join()
        custom_port.close()
        custom_carrier.join()
        pool_a.shutdown()
        reply
        "#,
    );
    assert_eq!(result, 42);
}

#[test]
fn inline_thread_pool_poller_wake_fd_and_channel() {
    let result = eval_kette_i64(
        r#"
        use std.collections.channel { Channel }
        use std.collections.pool { ThreadPool }

        let pool = ThreadPool.newInlineWithSize(2)
        let ch = Channel.newWithCapacity(4)

        let producer = pool.spawn({
            let i = 1
            while i <= 20 {
                ch.send(i)
                i = i + 1
            }
            ch.close()
        })

        let total = 0
        let consumer = pool.spawn({
            while true {
                try {
                    total = total + ch.receive()
                } catch {
                    _ => break
                }
            }
        })

        producer.join()
        consumer.join()
        pool.shutdown()
        total
        "#,
    );
    assert_eq!(result, 210);
}

#[test]
fn raw_platform_threads_without_any_scheduler() {
    let result = eval_kette_i64(
        r#"
        use std.threads { Thread }
        use std.sync { Mutex }

        let lock = Mutex.new()
        let score = 0

        let worker = Thread.newPlatform("raw-crash", {
            lock.withLock({
                Thread.sleep(10.ms)
            })
            signal "platform-boom"
        })
        worker.start()
        let ref = worker.monitor()

        let down_ok = receive {
            (:down, ^ref, who, (:exception, msg)) if who == worker and msg == "platform-boom" => 1
            after 1.s => 0
        }
        score = score + down_ok

        // Both joiners observe the same exception deterministically.
        let j1 = 0
        try worker.join() catch { "platform-boom" => j1 = 1 }
        let j2 = 0
        try worker.join() catch { "platform-boom" => j2 = 1 }
        score = score + j1 + j2

        let timed = receive {
            (:never,) => 0
            after 500.us => 1
        }
        let poll_zero = receive {
            (:never,) => 0
            after 0 => 1
        }
        score = score + timed + poll_zero
        score
        "#,
    );
    assert_eq!(result, 5);
}

#[test]
fn dropped_wake_ports_are_auto_reaped_via_weak_slots() {
    let vm = kette_vm();
    let mut thread = vm.attach();
    let boot = "KetteTools.evalFile(\"kette/std/startup.ktt\")\n\
        use std.threads { WakePort }\n\
        let i = 0\n\
        while i < 64 {\n\
            let p = WakePort.new()\n\
            i = i + 1\n\
        }\n\
        1\n";
    let res = thread
        .eval_file_with::<KetteRuntime, i64>(boot, |_, heap, _, _, value| {
            value.get(heap).to_i64().unwrap()
        })
        .expect("script");
    assert_eq!(res, 1);
    thread.heap().collect();
    let dead = vm.wake_ports().take_reaped();
    assert!(
        !dead.is_empty(),
        "expected dropped WakePorts to be reaped after full GC"
    );
    vm.note_shutdown();
}

#[test]
fn cooperative_cancel_unblocks_parked_virtual_thread_with_cleanup() {
    let result = eval_kette_i64(
        r#"
        use std.atomic { AtomicI64 }
        use std.collections.pool { ThreadPool }
        use std.threads { Thread }

        let pool = ThreadPool.newInlineWithSize(2)
        pool.ensurePoller()
        let flag = AtomicI64.new(0)
        let cleaned = AtomicI64.new(0)

        let waiter = pool.spawnNamed("futex-waiter", {
            let outcome = Thread.wait(flag, 0)
            if outcome == :cancelled and Thread.current().isCancelled() {
                cleaned.add(1)
            }
        })
        let sleeper = pool.spawnNamed("sleep-waiter", {
            Thread.sleep(60.s)
            if Thread.current().isCancelled() {
                cleaned.add(10)
            }
        })

        let w_ref = waiter.monitor()
        let s_ref = sleeper.monitor()

        Thread.sleep(25.ms)
        waiter.cancel()
        sleeper.cancel()

        waiter.join()
        sleeper.join()

        let w_down = receive {
            (:down, ^w_ref, _, :cancelled) => 100
            after 1.s => 0
        }
        let s_down = receive {
            (:down, ^s_ref, _, :cancelled) => 1000
            after 1.s => 0
        }

        pool.shutdown()
        cleaned.load() + w_down + s_down
        "#,
    );
    assert_eq!(result, 1111);
}

#[test]
fn call_wrapper_reply_alias_and_demonitor_auto_flush() {
    let result = eval_kette_i64(
        r#"
        use std.atomic { AtomicI64 }
        use std.collections.pool { ThreadPool }
        use std.threads { Thread, WakePort }

        let pool = ThreadPool.newWithSize(2)
        let score = 0

        // 1. Self-call guard
        try Thread.current().call(:ping) catch {
            :callingSelf => score = score + 1
        }

        // 2. Normal RPC + selective receive preserving unrelated notices + one-shot reply
        let me = Thread.current()
        me.send((:keep, 7))
        let echo = pool.spawn({
            receive {
                (:call, from, n) => {
                    from.send(n * 2)
                    // Second send on one-shot alias must be dropped silently.
                    from.send(999)
                }
            }
        })
        if echo.call(21) == 42 { score = score + 10 }
        echo.join()
        let kept = receive { (:keep, v) => v }
        if kept == 7 and Thread.mailboxLen() == 0 { score = score + 100 }

        // 3. Peer crash during call() rethrows the peer's exception with zero leaked messages
        let crasher = pool.spawn({
            receive { (:call, _, _) => signal "rpc-boom" }
        })
        try crasher.call(:go) catch {
            "rpc-boom" => score = score + 1000
        }
        try crasher.join() catch { _ => null }
        if Thread.mailboxLen() == 0 { score = score + 10000 }

        // 4. Timeout drops late reply at sender via Reply alias (zero mailbox leak)
        let late_sent = AtomicI64.new(0)
        let slow = pool.spawn({
            receive {
                (:call, from, _) => {
                    Thread.sleep(60.ms)
                    let delivered = from.send(:tooLate)
                    late_sent.store(if delivered { 1 } else { 2 })
                }
            }
        })
        try slow.call(:slow, 15.ms) catch {
            :timeout => score = score + 100000
        }
        slow.join()
        if late_sent.load() == 2 and Thread.mailboxLen() == 0 {
            score = score + 1000000
        }

        // 5. demonitor() auto-flushes an already-queued :down notice
        let brief = pool.spawn({ 1 })
        let ref = brief.monitor()
        brief.join()
        // :down is now queued; demonitor must remove it without leaving garbage.
        brief.demonitor(ref)
        if Thread.mailboxLen() == 0 { score = score + 10000000 }

        // 6. WakePort.take(duration) timed wait + Smi ns fast path
        let empty_port = WakePort.new()
        let got1 = empty_port.take(2.ms)
        let got2 = empty_port.take(100000)
        empty_port.close()
        if got1 == null and got2 == null { score = score + 100000000 }

        pool.shutdown()
        score
        "#,
    );
    assert_eq!(result, 111111111);
}

#[test]
fn futex_wake_one_skips_stale_waiter_and_edge_cases() {
    let result = eval_kette_i64(
        r#"
        use std.atomic { AtomicI64 }
        use std.collections.pool { ThreadPool }
        use std.threads { Thread, WakePort }

        let score = 0

        // 1. FutexTable::wakeOne skips already-cancelled waiter still in table and wakes T2.
        let port = WakePort.new()
        let flag = AtomicI64.new(0)
        let t1_res = AtomicI64.new(0)
        let t2_res = AtomicI64.new(0)

        let t1 = Thread.newVirtual("t1", {
            if Thread.wait(flag, 0) == :cancelled { t1_res.store(1) }
        }, port)
        let t2 = Thread.newVirtual("t2", {
            if Thread.wait(flag, 0) == :ok { t2_res.store(1) }
        }, port)
        t1.start()
        t2.start()
        // Park both t1 and t2 in FutexTable (t1 queued first, then t2).
        t1.mount()
        t2.mount()
        // Cancel t1 (marks Runnable, pushes to port) WITHOUT mounting t1 yet,
        // so t1 is still at the head of FutexTable when wakeOne runs.
        t1.cancel()
        flag.store(1)
        let woken = Thread.wakeOne(flag)
        // Drain port: both t1 and t2 must be runnable and finish.
        while true {
            let next = port.tryTake()
            if next == null { break }
            next.mount()
        }
        port.close()
        if woken == 1 and t1_res.load() == 1 and t2_res.load() == 1 {
            score = score + 1
        }

        // 2. Huge timeouts clamp cleanly without panicking Instant arithmetic.
        let pool = ThreadPool.newWithSize(2)
        let big_sleep = pool.spawn({ Thread.sleep(100000000000000000000.s) })
        let big_recv = pool.spawn({
            receive {
                (:ok,) => 1
                after 1000000000000000000000000000000 => 0
            }
        })
        Thread.sleep(15.ms)
        big_sleep.cancel()
        big_recv.send((:ok,))
        big_sleep.join()
        big_recv.join()
        score = score + 10

        // 3. Starting a virtual thread on an already-closed WakePort terminates it cleanly.
        let closed_port = WakePort.new()
        closed_port.close()
        let dead_on_start = Thread.newVirtual("dead", { 1 }, closed_port)
        dead_on_start.start()
        dead_on_start.join()
        if dead_on_start.exitReason() == :cancelled {
            score = score + 100
        }

        // 4. Rebinding a virtual thread from portA to portB detaches it from portA.
        let port_a = WakePort.new()
        let port_b = WakePort.new()
        let migrated = Thread.newVirtual("migrated", { 1 }, port_a)
        migrated.start()
        let rebound = migrated.setWakePort(port_b)
        port_a.close()
        let outcome = migrated.mount()
        port_b.close()
        if rebound and outcome == :terminated and migrated.exitReason() == :normal {
            score = score + 1000
        }

        // 5. Invalid timeout in thread.call() throws before registering a monitor.
        let idle = pool.spawn({ receive { (:stop,) => 0 } })
        let bad_threw = 0
        try idle.call(:hi, -5) catch {
            _ => bad_threw = 1
        }
        idle.send((:stop,))
        idle.join()
        if bad_threw == 1 and Thread.mailboxLen() == 0 {
            score = score + 10000
        }

        pool.shutdown()
        score
        "#,
    );
    assert_eq!(result, 11111);
}

#[test]
fn actor_traits_supervisor_and_task() {
    let result = eval_kette_i64(
        r#"
        use std.actors { ActorTraits, Supervisor, Task }
        use std.atomic { AtomicI64 }
        use std.collections.pool { ThreadPool }
        use std.threads { Thread }

        let pool = ThreadPool.newWithSize(2)
        let score = 0

        // 1. ActorTraits: onCall, onMessage, idleTimeout/onIdle, onStop completes before stop() returns.
        let stopped = AtomicI64.new(0)
        let Ticker = {
            actor*: ActorTraits
            idleTimeout: 5.ms
            total: 0
            ticks: 0
            onMessage: match |msg| {
                (:add, n) => { self.total = self.total + n }
                _ => null
            }
            onCall: match |req| {
                :state => (self.total, self.ticks)
                :crash => signal "boom"
                _ => signal (:unknown, req)
            }
            onIdle: {
                self.ticks = self.ticks + 1
            }
            onStop: |reason| {
                if reason == :normal {
                    stopped.store(1)
                }
            }
        }

        let actor = Ticker.spawn(pool)
        actor.send((:add, 7))
        actor.send((:add, 5))
        Thread.sleep(20.ms)
        let st = actor.call(:state)
        let stopRes = actor.stop()
        if st.0 == 12 and st.1 >= 1 and stopRes == :ok and stopped.load() == 1 and !actor.isAlive() {
            score = score + 1
        }

        // 2. Supervisor restarts crashed actor, wakes awaitRestart, and tears down on stop().
        let sup = Supervisor.start(pool)
        let w1 = sup.spawn(Ticker)
        let caught = 0
        try w1.call(:crash) catch {
            "boom" => caught = 1
        }
        let w2 = sup.awaitRestart(w1, 1.s)
        w2.send((:add, 99))
        let w2_state = w2.call(:state)
        let restarts = sup.restarts(w2)
        sup.stop()
        if caught == 1 and w2 != w1 and w2_state.0 == 99 and restarts == 1 and !w2.isAlive() {
            score = score + 10
        }

        // 3. Task.async / await and Thread.join() return values (virtual + platform).
        let t_ok = Task.async(pool, { 21 * 2 })
        let t_err = Task.async(pool, { signal "task-fail" })
        let t_slow = Task.async(pool, {
            Thread.sleep(2.s)
            999
        })
        let v_ok = t_ok.await()
        let v_err = 0
        try t_err.await() catch {
            "task-fail" => v_err = 1
        }
        let v_to = 0
        try t_slow.await(15.ms) catch {
            :timeout => v_to = 1
        }
        t_slow.thread.join()

        let virt = pool.spawn({ 123 })
        let plat = Thread.newPlatform("ret-plat", { 456 })
        plat.start()
        let jv = virt.join()
        let jp = plat.join()
        if v_ok == 42 and v_err == 1 and v_to == 1 and !t_slow.thread.isAlive() and jv == 123 and virt.result() == 123 and jp == 456 and plat.result() == 456 {
            score = score + 100
        }

        pool.shutdown()
        score
        "#,
    );
    assert_eq!(result, 111);
}

#[test]
fn tuples_immutability_equality_patterns_and_by_ref_messaging() {
    let result = eval_kette_i64(
        r#"
        use std.collections.hash_map { HashMap }
        use std.collections.pool { ThreadPool }
        use std.threads { Thread }

        let score = 0

        // 1. Grouping vs 0/1/2-tuples
        let x = 10
        let y = 10 + (x)
        let t0 = ()
        let t1 = (x,)
        let t2 = (:add, 42)
        let t2_trail = (:add, 42,)
        if y == 20 and Tuple.isTuple(t0) and t0.length == 0 and t0.toString() == "()" and Tuple.isTuple(t1) and t1.length == 1 and t1.0 == 10 and t1.toString() == "(10,)" and Tuple.isTuple(t2) and t2.length == 2 and t2.0 == :add and t2[1] == 42 and t2 == t2_trail and !Tuple.isTuple([1, 2]) and !Tuple.isTuple(x) {
            score = score + 1
        }

        // 2. Immutability
        let imm1 = 0
        try { t2[0] = :sub } catch { _ => imm1 = 1 }
        let imm2 = 0
        try { t2.1 = 99 } catch { _ => imm2 = 1 }
        if imm1 == 1 and imm2 == 1 and t2.0 == :add and t2.1 == 42 {
            score = score + 10
        }

        // 3. Structural equality + HashMap keys + conversion + spread
        let m = HashMap.new()
        m[(1, :a)] = 100
        let arr = t2.toArray()
        let rebuilt = Tuple.fromArray(arr)
        let sum3 = |a, b, c| { a + b + c }
        let spread_sum = sum3(...(10, 20, 12))
        if m[(1, :a)] == 100 and rebuilt == t2 and spread_sum == 42 {
            score = score + 100
        }

        // 4. Pattern matching (exact distinction from arrays, nested, multi-match, paren pattern)
        let (a, b) = (3, 4)
        let p_check = match (:ok, (10, 20)) {
            [:ok, _] => 0
            (:ok, (u, v)) => u + v
            _ => 0
        }
        let arr_not_tuple = match [1, 2] {
            (1, 2) => 0
            [1, 2] => 1
            _ => 0
        }
        let multi = match (a, b) {
            (3, 4) => 1
            _ => 0
        }
        let paren_pat = match :b {
            (:a | :b) as tag => if tag == :b { 1 } else { 0 }
            _ => 0
        }
        if a == 3 and b == 4 and p_check == 30 and arr_not_tuple == 1 and multi == 1 and paren_pat == 1 {
            score = score + 1000
        }

        // 5. Pure BY_REF tuple passes zero-copy (eq == true), while tuple with mutable element deep-clones
        let pool = ThreadPool.newWithSize(2)
        let shared = (:msg, 7, "hello")
        let mutArr = [1, 2, 3]
        let mixed = (:data, mutArr)

        let me = Thread.current()
        me.send(shared)
        me.send(mixed)
        mutArr[0] = 999

        let got_shared = receive { (:msg, 7, "hello") as t => t }
        let got_mixed = receive { (:data, copy) as t => (t, copy) }

        let by_ref_ok = got_shared.eq(shared)
        let cloned_ok = !got_mixed.0.eq(mixed) and got_mixed.1[0] == 1 and mutArr[0] == 999
        if by_ref_ok and cloned_ok {
            score = score + 10000
        }

        pool.shutdown()
        score
        "#,
    );
    assert_eq!(result, 11111);
}
