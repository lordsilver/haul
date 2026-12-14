use crate::host::{self, with};
use crate::net;
use std::cmp::Reverse;
use std::time::{Duration, Instant};

pub static PLATFORM: std::sync::OnceLock<v8::SharedRef<v8::Platform>> = std::sync::OnceLock::new();

fn pump_platform<'s>(scope: &mut v8::PinScope<'s, '_>) -> bool {
    let Some(platform) = PLATFORM.get() else {
        return false;
    };
    let mut ran = false;
    while v8::Platform::pump_message_loop(platform, scope, false) {
        ran = true;
    }
    if ran {
        scope.perform_microtask_checkpoint();
    }
    ran
}

thread_local! {
  pub static TASK_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn task_seq() -> u64 {
    TASK_SEQ.with(|seq| seq.get())
}

fn due_timers() -> Vec<u32> {
    with(|host| {
        let now = Instant::now();
        let mut due = Vec::new();
        while let Some(Reverse((at, _, id))) = host.timer_queue.peek().copied() {
            if at > now {
                break;
            }
            host.timer_queue.pop();
            due.push(id);
        }
        due
    })
}

fn next_timer_wait() -> Option<Duration> {
    with(|host| {
        while let Some(Reverse((at, _, id))) = host.timer_queue.peek().copied() {
            if !host.timers.contains_key(&id) {
                host.timer_queue.pop();
                continue;
            }
            return Some(at.saturating_duration_since(Instant::now()));
        }
        None
    })
}

fn run_timer<'s>(scope: &mut v8::PinScope<'s, '_>, id: u32) {
    let Some((realm, callback, args, interval, nesting)) = with(|host| {
        let timer = host.timers.get(&id)?;
        Some((
            timer.realm,
            v8::Global::clone(&timer.callback),
            timer.args.iter().map(v8::Global::clone).collect::<Vec<_>>(),
            timer.interval,
            timer.nesting,
        ))
    }) else {
        return;
    };
    if with(|host| host.realms[realm as usize].closed) {
        with(|host| host.timers.remove(&id));
        return;
    }
    match interval {
        Some(interval) => with(|host| {
            host.timer_seq += 1;
            let seq = host.timer_seq;
            host.timer_queue
                .push(Reverse((Instant::now() + interval, seq, id)));
        }),
        None => {
            with(|host| host.timers.remove(&id));
        }
    }
    let context = host::context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    let callback = v8::Local::new(scope, &callback);
    let mut values: Vec<v8::Local<v8::Value>> =
        args.iter().map(|arg| v8::Local::new(scope, arg)).collect();
    if let Some(first) = values.first()
        && let Some(marker) = first.number_value(scope)
    {
        if marker == -1.0 && values.len() == 1 {
            values[0] = v8::Number::new(scope, host::realm_now(realm)).into();
        } else if marker == -2.0 && values.len() == 1 {
            values[0] = crate::impls::misc::idle_deadline(scope);
        }
    }
    with(|host| host.current_nesting = nesting);
    if callback.is_function() {
        let global = context.global(scope).into();
        crate::impls::util::call_function(scope, callback, global, &values, "timer");
    } else {
        let source = callback.to_rust_string_lossy(scope);
        host::run_script(scope, realm, &source, "", 0, 0);
    }
    with(|host| host.current_nesting = 0);
}

fn run_network(items: Vec<net::Event>) {
    for item in items {
        match item {
            net::Event::Net(id, response) => {
                with(|host| host.pending_network = host.pending_network.saturating_sub(1));
                crate::impls::performance::transfer_finished();
                if let Some(then) = net::continuation(id, &response) {
                    host::queue_task(0, Box::new(move |scope| then(scope, response)));
                }
            }
            net::Event::WorkerMessage(worker, bytes) => {
                let realm = with(|host| host.objects[worker as usize].realm);
                host::queue_task(
                    realm,
                    Box::new(move |scope| {
                        crate::impls::worker_thread::deliver_to_owner(scope, worker, &bytes)
                    }),
                );
            }
        }
    }
}

thread_local! {
  static IDLE: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) };
}

pub fn idle_totals() -> (f64, f64) {
    IDLE.with(|idle| idle.get())
}

/// Runs the V8 event loop until `done()` returns true, `deadline` elapses, the
/// session halts, or no timers, network requests, workers, or platform tasks
/// remain. Returns `true` when the loop exited because nothing remains to wait
/// on (completely idle).
pub fn run_until<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    deadline: Instant,
    mut done: impl FnMut() -> bool,
) -> bool {
    loop {
        if done() || Instant::now() >= deadline || crate::session::current_halted() {
            return false;
        }
        if pump_platform(scope) {
            crate::impls::node::run_insertion_steps(scope);
        }
        let ready = net::take_ready(None);
        if !ready.is_empty() {
            run_network(ready);
        }
        for id in due_timers() {
            host::queue_task(0, Box::new(move |scope| run_timer(scope, id)));
        }
        let task = with(|host| host.tasks.pop_front());
        if let Some((realm, task)) = task {
            let known = with(|host| (realm as usize) < host.realms.len());
            let context = if known {
                host::context_of(scope, realm)
            } else {
                scope.get_current_context()
            };
            let scope = &mut v8::ContextScope::new(scope, context);
            let task_start = host::host_now();
            TASK_SEQ.with(|seq| seq.set(seq.get() + 1));
            task(scope);
            let entry = host::js_enter();
            scope.perform_microtask_checkpoint();
            host::js_exit(entry, None, "microtasks");
            let task_end = host::host_now();
            if task_end - task_start >= 8.0 {
                host::log(format!(
                    "{task_start:8.1} task realm {realm} took {:.1} ms",
                    task_end - task_start
                ));
            }
            crate::impls::performance::long_task(task_start, task_end);
            crate::impls::node::run_insertion_steps(scope);
            continue;
        }
        let wait = next_timer_wait();
        let pending = net::pending() + crate::impls::worker_thread::active();
        if wait.is_none() && pending == 0 && !pump_platform(scope) {
            return true;
        }
        let limit = deadline.saturating_duration_since(Instant::now());
        let wait = wait
            .unwrap_or(limit)
            .min(limit)
            .min(Duration::from_millis(4));
        let idle_start = Instant::now();
        if pending > 0 {
            let ready = net::take_ready(Some(wait));
            IDLE.with(|idle| {
                idle.set((
                    idle.get().0 + idle_start.elapsed().as_secs_f64() * 1000.0,
                    idle.get().1,
                ))
            });
            run_network(ready);
        } else if !wait.is_zero() {
            std::thread::sleep(wait);
            IDLE.with(|idle| {
                idle.set((
                    idle.get().0,
                    idle.get().1 + idle_start.elapsed().as_secs_f64() * 1000.0,
                ))
            });
        }
    }
}
