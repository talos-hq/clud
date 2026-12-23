//! Limit how long a dial waits for DNS without spawning a resolver on every retry.
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use event_listener::{Event, Listener};

use crate::sync::{Deadline, Mutex, MutexGuard};
use std::time::Duration;

type Answer = io::Result<Vec<SocketAddr>>;
const STATE_HOLD_BUDGET: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
struct Lookup {
    answer: OnceLock<Answer>,
    ready: Event,
}

impl Lookup {
    fn wait(&self, deadline: Deadline) -> Option<&Answer> {
        let listener = self.ready.listen();
        if self.answer.get().is_none() {
            listener.wait_timeout(deadline.remaining());
        }
        self.answer.get()
    }
}

#[derive(Debug, Default)]
pub(super) struct Resolver {
    state: Mutex<State>,
    fallback_warned: AtomicBool,
}

#[derive(Debug, Default)]
struct State {
    pending: Option<Arc<Lookup>>,
    previous: Vec<SocketAddr>,
}

impl Resolver {
    /// Try current DNS first. The verified peer takes precedence over
    /// in-process DNS answers from an earlier request when DNS is down.
    /// Prints a one-time warning per outage whenever a cached address is used.
    pub(super) fn with_fallback(
        &self,
        host: &str,
        port: u16,
        wait: Duration,
        peer: Option<SocketAddr>,
    ) -> Answer {
        let host_owned = host.to_owned();
        let host_for_warn = host.to_owned();
        self.with_fallback_using(
            wait,
            peer,
            move || {
                (host_owned.as_str(), port)
                    .to_socket_addrs()
                    .map(Iterator::collect)
            },
            || {
                eprintln!(
                    "remote: warning: DNS lookup for {host_for_warn} failed; \
                     falling back to cached address."
                );
            },
        )
    }

    fn with_fallback_using(
        &self,
        wait: Duration,
        peer: Option<SocketAddr>,
        lookup: impl FnOnce() -> Answer + Send + 'static,
        on_fallback: impl FnOnce(),
    ) -> Answer {
        let deadline = Deadline::after(wait);
        let fresh = self.resolve_until(deadline, lookup);
        if fresh.as_ref().is_ok_and(|addresses| !addresses.is_empty()) {
            self.fallback_warned.store(false, Ordering::Relaxed);
            return fresh;
        }
        let mut fallback: Vec<_> = peer.into_iter().collect();
        if let Ok(state) = self.lock_state(deadline) {
            fallback.extend_from_slice(&state.previous);
        }
        if fallback.is_empty() {
            return fresh;
        }
        if !self.fallback_warned.swap(true, Ordering::Relaxed) {
            on_fallback();
        }
        Ok(fallback)
    }

    #[track_caller]
    fn lock_state(&self, deadline: Deadline) -> io::Result<MutexGuard<'_, State>> {
        self.state
            .lock_for(deadline, STATE_HOLD_BUDGET)
            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))
    }

    fn resolve_until(
        &self,
        deadline: Deadline,
        lookup: impl FnOnce() -> Answer + Send + 'static,
    ) -> Answer {
        let pending = {
            let mut state = self.lock_state(deadline)?;
            match &state.pending {
                Some(pending) => Arc::clone(pending),
                None => {
                    let pending = Arc::new(Lookup::default());
                    let worker = Arc::clone(&pending);
                    std::thread::Builder::new()
                        .name("clud-relay-dns".into())
                        .spawn(move || {
                            let answer =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(lookup))
                                    .unwrap_or_else(|_| Err(io::ErrorKind::BrokenPipe.into()));
                            let _ = worker.answer.set(answer);
                            worker.ready.notify(usize::MAX);
                        })?;
                    state.pending = Some(Arc::clone(&pending));
                    pending
                }
            }
        };
        // Keep a timed-out lookup available to a later retry. The platform
        // resolver cannot be cancelled, and waiters must not spawn duplicates.
        let answer = pending.wait(deadline).ok_or(io::ErrorKind::TimedOut)?;
        if let Ok(mut state) = self.lock_state(deadline) {
            if state
                .pending
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &pending))
            {
                state.pending = None;
                if let Ok(addresses) = answer {
                    if !addresses.is_empty() {
                        state.previous.clone_from(addresses);
                    }
                }
            }
        }
        answer.as_ref().cloned().map_err(|error| {
            error.raw_os_error().map_or_else(
                || io::Error::new(error.kind(), error.to_string()),
                io::Error::from_raw_os_error,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_prior_answer_survives_dns_failure_between_http_and_websocket() {
        let resolver = Resolver::default();
        let address = "192.0.2.1:443".parse().unwrap();
        let verified = "[2001:db8::1]:443".parse().unwrap();
        let wait = Duration::from_secs(2);
        let warnings = std::cell::Cell::new(0usize);
        assert_eq!(
            resolver
                .with_fallback_using(
                    wait,
                    None,
                    move || Ok(vec![address]),
                    || { warnings.set(warnings.get() + 1) }
                )
                .unwrap(),
            [address]
        );
        assert_eq!(warnings.get(), 0);
        assert_eq!(
            resolver
                .with_fallback_using(
                    wait,
                    Some(verified),
                    || Err(io::ErrorKind::NotFound.into()),
                    || warnings.set(warnings.get() + 1),
                )
                .unwrap(),
            [verified, address]
        );
        assert_eq!(warnings.get(), 1, "first DNS fallback must warn");
        assert_eq!(
            resolver
                .with_fallback_using(
                    wait,
                    None,
                    || Ok(vec![]),
                    || warnings.set(warnings.get() + 1),
                )
                .unwrap(),
            [address]
        );
        assert_eq!(
            warnings.get(),
            1,
            "repeated fallbacks during the same DNS outage must not spam"
        );
        // Once fresh DNS recovers, a later outage warns again.
        assert_eq!(
            resolver
                .with_fallback_using(
                    wait,
                    None,
                    move || Ok(vec![address]),
                    || { warnings.set(warnings.get() + 1) }
                )
                .unwrap(),
            [address]
        );
        assert_eq!(
            resolver
                .with_fallback_using(
                    wait,
                    None,
                    || Err(io::ErrorKind::NotFound.into()),
                    || warnings.set(warnings.get() + 1),
                )
                .unwrap(),
            [address]
        );
        assert_eq!(
            warnings.get(),
            2,
            "a new DNS outage after recovery must warn"
        );
    }

    #[test]
    fn a_short_wait_gets_the_verified_peer_while_another_dial_waits_for_dns() {
        let resolver = Arc::new(Resolver::default());
        let peer = "192.0.2.1:443".parse().unwrap();
        let (started, ready) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let waiting = {
            let resolver = Arc::clone(&resolver);
            std::thread::spawn(move || {
                resolver.resolve_until(Deadline::after(Duration::from_secs(5)), move || {
                    started.send(()).unwrap();
                    released.recv().map_err(io::Error::other)?;
                    Ok(vec![peer])
                })
            })
        };
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let answer = resolver.with_fallback_using(
            Duration::from_millis(20),
            Some(peer),
            || {
                panic!("the in-flight lookup should be shared");
            },
            || {},
        );
        release.send(()).unwrap();
        assert_eq!(answer.unwrap(), [peer]);
        assert_eq!(waiting.join().unwrap().unwrap(), [peer]);
    }

    #[test]
    fn a_timed_out_lookup_is_reused_then_refreshed() {
        let resolver = Resolver::default();
        let old = "192.0.2.1:443".parse().unwrap();
        let new = "[2001:db8::1]:443".parse().unwrap();
        let (release, wait) = mpsc::channel();
        let timed_out = resolver.resolve_until(Deadline::after(Duration::ZERO), move || {
            wait.recv().unwrap();
            Ok(vec![old])
        });
        assert_eq!(timed_out.unwrap_err().kind(), io::ErrorKind::TimedOut);
        release.send(()).unwrap();
        assert_eq!(
            resolver
                .resolve_until(Deadline::after(Duration::from_secs(2)), || panic!(
                    "duplicate lookup"
                ))
                .unwrap(),
            [old]
        );
        assert_eq!(
            resolver
                .resolve_until(Deadline::after(Duration::from_secs(2)), move || Ok(vec![
                    new
                ]))
                .unwrap(),
            [new]
        );
    }
}
