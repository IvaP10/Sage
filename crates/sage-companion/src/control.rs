use crate::{CompanionError, CompanionResult, MAX_OFFER_SECONDS};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

struct Shared {
    stopped: AtomicBool,
    changed: Notify,
    parent: Option<TransferControl>,
    depth: u8,
}

/// Sticky cooperative Stop, usable from the native UI while preparation,
/// readback or network work runs off the UI thread. Requesting Stop is not
/// cancellation settlement; already committed content remains committed.
#[derive(Clone)]
pub struct TransferControl {
    shared: Arc<Shared>,
}
impl Default for TransferControl {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                stopped: AtomicBool::new(false),
                changed: Notify::new(),
                parent: None,
                depth: 0,
            }),
        }
    }
}
impl TransferControl {
    /// A transfer may stop independently while its enclosing connection and
    /// profile retain the ability to stop all descendants immediately.
    pub fn child(&self) -> CompanionResult<Self> {
        if self.shared.depth >= 8 {
            return Err(CompanionError::InvalidState);
        }
        self.check()?;
        Ok(Self {
            shared: Arc::new(Shared {
                stopped: AtomicBool::new(false),
                changed: Notify::new(),
                parent: Some(self.clone()),
                depth: self.shared.depth + 1,
            }),
        })
    }

    pub(crate) fn descends_from(&self, ancestor: &Self) -> bool {
        let mut current = Some(self);
        while let Some(control) = current {
            if Arc::ptr_eq(&control.shared, &ancestor.shared) {
                return true;
            }
            current = control.shared.parent.as_ref();
        }
        false
    }
    pub fn request_stop(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.changed.notify_waiters();
    }
    pub fn stop_requested(&self) -> bool {
        self.shared.stopped.load(Ordering::Acquire)
            || self
                .shared
                .parent
                .as_ref()
                .is_some_and(Self::stop_requested)
    }
    pub(crate) fn check(&self) -> CompanionResult<()> {
        if self.stop_requested() {
            Err(CompanionError::Cancelled)
        } else {
            Ok(())
        }
    }
    pub(crate) async fn cancelled(&self) {
        use std::future::Future;
        let mut current = Some(self);
        let mut changes = Vec::new();
        while let Some(control) = current {
            let mut changed = Box::pin(control.shared.changed.notified());
            changed.as_mut().enable();
            changes.push(changed);
            current = control.shared.parent.as_ref();
        }
        if self.stop_requested() {
            return;
        }
        std::future::poll_fn(|cx| {
            for changed in &mut changes {
                if changed.as_mut().poll(cx).is_ready() {
                    return std::task::Poll::Ready(());
                }
            }
            std::task::Poll::Pending
        })
        .await;
    }
}
impl fmt::Debug for TransferControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferControl")
            .field("stop_requested", &self.stop_requested())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct TransferOptions {
    pub lifetime: Duration,
    pub control: TransferControl,
}
impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            lifetime: Duration::from_secs(MAX_OFFER_SECONDS),
            control: TransferControl::default(),
        }
    }
}
impl From<Duration> for TransferOptions {
    fn from(lifetime: Duration) -> Self {
        Self {
            lifetime,
            control: TransferControl::default(),
        }
    }
}
