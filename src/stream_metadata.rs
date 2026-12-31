//! Metadata shared by the endpoints of a stream.
use std::sync::{Arc, Mutex};

use crate::stream_observer::{Kind, TypedControl};
use crate::stream_registry::{StreamInfo, registry};

/// Metadata shared by a stream's reader and writer through their `Arc`-owned
/// storage. Owning one endpoint does not give exclusive access to that storage,
/// so setters need interior mutability to update metadata visible to both ends.
/// The mutex keeps these updates thread-safe and independent of the locks used
/// for sample transfer; ordinary sample transfer does not acquire this mutex.
#[derive(Debug)]
pub(crate) struct Metadata {
    pub kind: Kind,
    info: Mutex<StreamInfo>,
}
impl Metadata {
    pub fn new<T: 'static>(id: usize, messages: bool) -> Arc<Self> {
        let mut registry = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.streams.retain(|_, (m, _)| m.strong_count() > 0);
        let ret = Arc::new(Self {
            kind: Kind::of::<T>(messages),
            info: Mutex::new(StreamInfo::new::<T>(id, messages)),
        });
        registry.streams.insert(id, (Arc::downgrade(&ret), None));
        ret
    }
    pub fn register<T: 'static>(id: usize, control: Arc<TypedControl<T>>) {
        let control: Arc<dyn std::any::Any + Send + Sync> = control;
        if let Some(entry) = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .streams
            .get_mut(&id)
        {
            entry.1 = Some(Arc::downgrade(&control));
        }
    }
    #[must_use]
    pub fn info(&self) -> StreamInfo {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    #[must_use]
    pub fn name(&self) -> String {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name()
            .to_string()
    }
    #[must_use]
    pub(crate) fn has_name(&self, name: &str) -> bool {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name()
            == name
    }

    pub fn set_name(&self, requested: impl Into<String>) {
        self.assign_name(requested.into(), true);
    }
    pub fn set_auto_name(&self, requested: String) {
        self.assign_name(requested, false);
    }
    fn assign_name(&self, requested: String, explicit: bool) {
        if requested.is_empty() {
            return;
        }
        let registry = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = {
            let info = self
                .info
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !explicit && info.named() {
                return;
            }
            info.id()
        };
        let mut name = requested.clone();
        let mut suffix = 0;
        while registry.name_is_taken(&name, Some(id)) {
            suffix += 1;
            name = if suffix == 1 {
                format!("{requested}-{id}")
            } else {
                format!("{requested}-{id}-{suffix}")
            };
        }
        let mut info = self
            .info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        info.set_name(name, explicit);
    }
    #[must_use]
    pub fn sample_rate(&self) -> Option<f64> {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sample_rate_hz()
    }
    pub fn set_sample_rate(&self, rate: f64) -> crate::Result<()> {
        if !rate.is_finite() || rate <= 0.0 {
            return Err(crate::Error::msg("sample rate must be finite and positive"));
        }
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_sample_rate(rate);
        Ok(())
    }
    /// Mark completion once the producer and any outstanding write window close.
    pub fn set_ended(&self) {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_ended();
    }

    #[cfg(test)]
    #[must_use]
    pub fn ended(&self) -> bool {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ended()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_name_replaces_and_releases_the_automatic_name() {
        let first_id = crate::NEXT_STREAM_ID.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        let first = Metadata::new::<u8>(first_id, false);
        let second = Metadata::new::<u8>(first_id + 1, false);
        let automatic = format!("auto/Tee-test-{first_id}/dst1");
        let explicit = format!("filtered-test-{first_id}");

        first.set_auto_name(automatic.clone());
        assert_eq!(first.name(), automatic);
        assert!(!first.info().named());
        first.set_name(&explicit);
        assert!(first.info().named());

        second.set_auto_name(automatic.clone());
        assert_eq!(second.name(), automatic);

        first.set_auto_name(automatic);
        assert!(first.info().named());
        assert_eq!(first.name(), explicit);
    }

    #[test]
    fn explicit_names_cannot_claim_another_streams_generated_name() {
        let first_id = crate::NEXT_STREAM_ID.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        let second_id = first_id + 1;
        let first = Metadata::new::<u8>(first_id, false);
        let requested = format!("stream-{second_id}");
        first.set_name(&requested);
        assert_eq!(first.name(), format!("{requested}-{first_id}"));
        assert!(first.info().named());
        let second = Metadata::new::<u8>(second_id, false);
        assert_eq!(second.name(), requested);
        assert!(!second.info().named());
    }
}
