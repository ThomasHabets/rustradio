//! Process-wide inventory of live stream metadata.
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::stream_metadata::Metadata;
use crate::stream_observer::TypedControl;

/// Snapshot of a live process stream's metadata.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct StreamInfo {
    /// Process-wide stream identity, shared by both endpoints.
    pub id: usize,
    /// Name assigned explicitly to this stream, if any.
    #[serde(rename = "name")]
    pub explicit_name: Option<String>,
    /// Automatic producer/output name, independent of explicit naming.
    #[serde(default)]
    pub auto_name: Option<String>,
    /// Rust sample or message type.
    pub sample_type: String,
    /// Whether items are individually owned messages rather than copying samples.
    pub messages: bool,
    /// Samples (or messages) per second, when known.
    pub sample_rate_hz: Option<f64>,
    /// The producer and any outstanding write window have finished.
    /// Buffered items may still remain for the consumer to read.
    pub ended: bool,
}

impl StreamInfo {
    /// Return the explicit name, automatic output name, or `stream-{id}`.
    #[must_use]
    pub fn name(&self) -> String {
        self.explicit_name
            .clone()
            .or_else(|| self.auto_name.clone())
            .unwrap_or_else(|| format!("stream-{}", self.id))
    }
}

pub(crate) type Registry = HashMap<usize, (Weak<Metadata>, Option<Weak<dyn Any + Send + Sync>>)>;
pub(crate) fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// List live process streams, ordered by name, including custom item types.
///
/// Both endpoints and their outstanding buffer windows share one registration.
/// Registrations hold weak metadata references and do not keep buffers alive or
/// affect stream EOF. Expired registrations are removed when listing or creating
/// streams. Returned snapshots do not retain their stream's registration.
#[must_use]
pub fn streams() -> Vec<StreamInfo> {
    let mut entries: Vec<_> = registered()
        .into_iter()
        .map(|metadata| metadata.info())
        .collect();
    entries.sort_by_cached_key(StreamInfo::name);
    entries
}

pub(crate) fn registered() -> Vec<Arc<Metadata>> {
    let mut registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.retain(|_, (metadata, _)| metadata.strong_count() > 0);
    registry
        .values()
        .filter_map(|(metadata, _)| metadata.upgrade())
        .collect()
}

#[cfg(all(feature = "unstable", not(target_arch = "wasm32")))]
pub(crate) fn registered_kind(id: usize) -> Option<crate::stream_observer::Kind> {
    let registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.get(&id)?.0.upgrade().map(|metadata| metadata.kind)
}

// Transport adapters use this to attach callbacks without retaining sample
// storage. A mismatched item type is rejected by the checked downcast.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn lookup<T: 'static>(id: usize) -> Option<(Arc<Metadata>, Arc<TypedControl<T>>)> {
    let registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (metadata, control) = registry.get(&id)?;
    Some((
        metadata.upgrade()?,
        control
            .as_ref()?
            .upgrade()?
            .downcast::<TypedControl<T>>()
            .ok()?,
    ))
}
