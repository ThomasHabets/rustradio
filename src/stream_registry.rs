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
    id: usize,
    name: String,
    named: bool,
    sample_type: String,
    messages: bool,
    sample_rate_hz: Option<f64>,
    ended: bool,
}

impl StreamInfo {
    pub(crate) fn new<T>(id: usize, messages: bool) -> Self {
        Self {
            id,
            name: format!("stream-{id}"),
            named: false,
            sample_type: std::any::type_name::<T>().into(),
            messages,
            sample_rate_hz: None,
            ended: false,
        }
    }

    /// Process-wide stream identity, shared by both endpoints.
    #[must_use]
    pub fn id(&self) -> usize {
        self.id
    }

    /// Return the stream's current name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the application explicitly named the stream.
    #[must_use]
    pub fn named(&self) -> bool {
        self.named
    }

    /// Rust sample or message type.
    #[must_use]
    pub fn sample_type(&self) -> &str {
        &self.sample_type
    }

    /// Whether items are individually owned messages rather than copying samples.
    #[must_use]
    pub fn messages(&self) -> bool {
        self.messages
    }

    /// Samples (or messages) per second, when known.
    #[must_use]
    pub fn sample_rate_hz(&self) -> Option<f64> {
        self.sample_rate_hz
    }

    /// Whether the producer and any outstanding write window have finished.
    /// Buffered items may still remain for the consumer to read.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.ended
    }

    pub(crate) fn set_name(&mut self, name: impl Into<String>, named: bool) {
        self.name = name.into();
        self.named = named;
    }

    pub(crate) fn set_sample_rate(&mut self, rate: f64) {
        self.sample_rate_hz = Some(rate);
    }

    pub(crate) fn set_ended(&mut self) {
        self.ended = true;
    }
}

type StreamEntry = (Weak<Metadata>, Option<Weak<dyn Any + Send + Sync>>);

#[derive(Default)]
pub(crate) struct Registry {
    pub(crate) streams: HashMap<usize, StreamEntry>,
    download_names: HashMap<String, Weak<str>>,
}

impl Registry {
    pub(crate) fn name_is_taken(&self, name: &str, stream_id: Option<usize>) -> bool {
        // The default name belongs to its stream ID, even before allocation.
        if let Some(suffix) = name.strip_prefix("stream-")
            && let Ok(owner) = suffix.parse::<usize>()
            && suffix == owner.to_string()
            && Some(owner) != stream_id
        {
            return true;
        }
        self.download_names
            .get(name)
            .is_some_and(|name| name.strong_count() > 0)
            || self.streams.iter().any(|(&id, (metadata, _))| {
                Some(id) != stream_id && metadata.upgrade().is_some_and(|m| m.has_name(name))
            })
    }
}

/// Hold the download name while an IQ server lists the resource.
#[cfg(all(feature = "unstable", not(target_arch = "wasm32")))]
pub(crate) fn reserve_download_name(name: &str) -> crate::Result<Arc<str>> {
    let mut registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry
        .download_names
        .retain(|_, name| name.strong_count() > 0);
    // Different servers can expose the same manual name at their own endpoints.
    if let Some(reserved) = registry.download_names.get(name).and_then(Weak::upgrade) {
        return Ok(reserved);
    }
    if registry.name_is_taken(name, None) {
        return Err(crate::Error::msg(format!(
            "IQ resource name {name:?} is already in use or reserved"
        )));
    }
    let reserved: Arc<str> = Arc::from(name);
    registry
        .download_names
        .insert(name.to_owned(), Arc::downgrade(&reserved));
    Ok(reserved)
}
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
    let mut entries: Vec<_> = registered().into_iter().map(|(info, _)| info).collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

pub(crate) fn registered() -> Vec<(StreamInfo, crate::stream_observer::Kind)> {
    let mut registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry
        .streams
        .retain(|_, (metadata, _)| metadata.strong_count() > 0);
    registry
        .streams
        .values()
        .filter_map(|(metadata, _)| metadata.upgrade().map(|m| (m.info(), m.kind)))
        .collect()
}

#[cfg(all(feature = "unstable", not(target_arch = "wasm32")))]
pub(crate) fn registered_kind(id: usize) -> Option<crate::stream_observer::Kind> {
    let registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry
        .streams
        .get(&id)?
        .0
        .upgrade()
        .map(|metadata| metadata.kind)
}

// Transport adapters use this to attach callbacks without retaining sample
// storage. A mismatched item type is rejected by the checked downcast.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn lookup<T: 'static>(id: usize) -> Option<(Arc<Metadata>, Arc<TypedControl<T>>)> {
    let registry = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (metadata, control) = registry.streams.get(&id)?;
    Some((
        metadata.upgrade()?,
        control
            .as_ref()?
            .upgrade()?
            .downcast::<TypedControl<T>>()
            .ok()?,
    ))
}
