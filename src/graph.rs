/*! Graphs contain blocks connected by streams, and run them.
 */
use std::fmt::Write;

use crate::{Error, Result};
use log::{info, trace};

use crate::block::{Block, BlockRet};
use crate::sys::{Instant, get_cpu_time, sleep};

/// Snapshot of the blocks and connected streams in a graph.
#[derive(Debug, Default)]
#[cfg(feature = "unstable")]
pub struct GraphTopology {
    /// Block names in insertion order. A block's index identifies its instance.
    pub blocks: Vec<String>,
    /// Directed connections between blocks.
    pub connections: Vec<GraphConnection>,
}

/// A stream joining two blocks in a graph.
#[derive(Debug)]
#[cfg(feature = "unstable")]
pub struct GraphConnection {
    /// Index of the block writing the stream.
    pub source: usize,
    /// Index of the block reading the stream.
    pub target: usize,
    /// Name of the stream.
    pub stream_name: String,
    /// Sample or message rate, when known.
    pub sample_rate_hz: Option<f64>,
}

#[cfg(feature = "unstable")]
impl GraphTopology {
    pub(crate) fn from_blocks<'a>(blocks: impl Iterator<Item = &'a dyn Block>) -> Self {
        let mut topology = Self::default();
        let mut producers = std::collections::HashMap::new();
        let mut inputs = Vec::new();
        for (index, block) in blocks.enumerate() {
            topology.blocks.push(block.block_name().to_owned());
            producers.extend(block.output_stream_ids().into_iter().map(|id| (id, index)));
            inputs.extend(block.input_stream_ids().into_iter().map(|id| (id, index)));
        }
        #[allow(unused)]
        let streams: std::collections::HashMap<_, _> = crate::stream_registry::streams()
            .into_iter()
            .map(|info| (info.id, info))
            .collect();
        #[cfg(feature = "unstable")]
        for (id, target) in inputs {
            if let Some(&source) = producers.get(&id) {
                let stream = streams.get(&id);
                topology.connections.push(GraphConnection {
                    source,
                    target,
                    stream_name: stream.map_or_else(|| format!("stream-{id}"), |info| info.name()),
                    sample_rate_hz: stream.and_then(|info| info.sample_rate_hz),
                });
            }
        }
        topology
    }
}

/// Per-block handling of wait requests that exceed a stream's hard capacity.
#[derive(Default)]
pub(crate) struct StreamWaitState {
    warned: bool,
}

impl StreamWaitState {
    pub(crate) fn limit(
        &mut self,
        name: &str,
        stream: &dyn crate::stream::StreamWait,
        need: usize,
    ) -> usize {
        let Some(capacity) = stream.wait_capacity() else {
            return need;
        };
        if need > capacity {
            if !self.warned {
                log::warn!(
                    "Block {name} requested {need} samples or slots on stream {}, \
                     exceeding its capacity of {capacity}; limiting the wait to capacity",
                    stream.id(),
                );
                self.warned = true;
            }
            capacity
        } else {
            need
        }
    }
}

/**
Abstraction over graph executors. Use [`GraphBuildExt::add`] for an unboxed block.
*/
pub trait GraphBuild {
    /// Add an already boxed block to the graph.
    fn add_boxed(&mut self, b: Box<dyn Block>);

    /// Capture the graph topology after adding its blocks and before running it.
    /// Executors that do not expose topology return `None`.
    #[cfg(feature = "unstable")]
    fn topology(&self) -> Option<GraphTopology> {
        None
    }

    /// Return a cancellation token, for asynchronously stopping the
    /// graph, for example if the user presses Ctrl-C.
    ///
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rustradio::graph::{GraphBuild, GraphRunner};
    /// let mut g = rustradio::graph::Graph::new();
    /// let cancel = g.cancel_token();
    /// ctrlc::set_handler(move || {
    ///     cancel.cancel();
    /// }).expect("failed to set Ctrl-C handler");
    /// g.run()?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    #[must_use]
    fn cancel_token(&self) -> CancellationToken;
}

pub trait GraphRunner: GraphBuild + GraphStats {
    /// Run the graph.
    ///
    /// Runs the graph until all the blocks are "done", or until the graph is
    /// cancelled.
    fn run(&mut self) -> Result<()>;
}

pub trait GraphStats {
    /// Return a string with stats about where time went.
    #[must_use]
    fn generate_stats(&self) -> Option<String>;
}

/// Convenience methods for concrete and dynamic graph runners.
///
/// This needs to be a separate trait because the generic method prevents
/// creating `dyn GraphBuildExt`, but we need `dyn GraphRunner`.
pub trait GraphBuildExt: GraphBuild {
    /// Add a block to the graph, boxing it for storage.
    fn add(&mut self, block: impl Block + 'static) {
        self.add_boxed(Box::new(block));
    }
}

impl<G: GraphBuild + ?Sized> GraphBuildExt for G {}

/**
A graph is a thing that RustRadio runs, to let blocks "talk to each
other" via streams.

# Example

```
use rustradio::graph::{Graph, GraphRunner, GraphBuildExt};
use rustradio::Complex;
use rustradio::blocks::{FileSource,RtlSdrDecode,AddConst,NullSink};
let (src, src_out) = FileSource::new("/dev/null")?;
let (dec, dec_out) = RtlSdrDecode::new(src_out)?;
let (add, add_out) = AddConst::new(dec_out, Complex::new(1.1, 2.0))?;
let sink = NullSink::new(add_out);
let mut g = Graph::new();
g.add(src);
g.add(dec);
g.add(add);
g.add(sink);
g.run()?;
# Ok::<(), anyhow::Error>(())
```
*/
pub struct Graph {
    spent_time: Option<std::time::Duration>,
    spent_cpu_time: Option<std::time::Duration>,
    blocks: Vec<Option<Box<dyn Block>>>,
    // Names are captured when blocks are added, outside the work loop.
    block_names: Vec<String>,
    cancel_token: CancellationToken,
    times: Vec<std::time::Duration>,
    cpu_times: Vec<std::time::Duration>,
}

impl Graph {
    /// Create a new flowgraph.
    #[must_use]
    pub fn new() -> Self {
        Self {
            spent_time: None,
            spent_cpu_time: None,
            blocks: Vec::new(),
            block_names: Vec::new(),
            times: Vec::new(),
            cpu_times: Vec::new(),
            cancel_token: CancellationToken::new(),
        }
    }
}

impl GraphBuild for Graph {
    fn add_boxed(&mut self, b: Box<dyn Block>) {
        self.block_names.push(b.block_name().to_owned());
        self.blocks.push(Some(b));
    }

    #[cfg(feature = "unstable")]
    fn topology(&self) -> Option<GraphTopology> {
        Some(GraphTopology::from_blocks(
            self.blocks.iter().filter_map(Option::as_deref),
        ))
    }

    fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }
}

impl GraphRunner for Graph {
    fn run(&mut self) -> Result<()> {
        let st = Instant::now();
        let start_run_cpu = get_cpu_time();
        self.times
            .resize(self.blocks.len(), std::time::Duration::default());
        self.cpu_times
            .resize(self.blocks.len(), std::time::Duration::default());
        let mut wait_states: Vec<_> = (0..self.blocks.len())
            .map(|_| StreamWaitState::default())
            .collect();
        loop {
            // TODO: this logic is a bit flawed. If we have cycles, then
            // `WaitForStream` from all blocks could still signal progress. Can
            // also happen if blocks are registered in non-stream order.
            let mut done = true;
            let mut all_idle = true;
            if self.cancel_token.is_canceled() {
                break;
            }
            for (n, slot) in self.blocks.iter_mut().enumerate() {
                let Some(b) = slot.as_mut() else { continue };
                let mut finished = false;
                let name = &self.block_names[n];
                let st = Instant::now();
                let st_cpu = get_cpu_time();
                let ret = b
                    .work()
                    .map_err(|e| Error::wrap(e, format!("in block {name}")))?;

                self.times[n] += st.elapsed();
                self.cpu_times[n] += get_cpu_time() - st_cpu;
                match ret {
                    BlockRet::Again => {
                        // Block did something.
                        //trace!("… {name} was not starved");
                        done = false;
                        all_idle = false;
                    }
                    BlockRet::Pending => {
                        done = false;
                    }
                    BlockRet::WaitForStream(stream, need) => {
                        wait_states[n].limit(name, stream, need);
                        let closed = stream.closed();
                        if b.eof() || closed {
                            finished = true;
                        }
                    }
                    BlockRet::EOF => {
                        finished = true;
                    }
                }
                if finished {
                    slot.take();
                    // Closing a completed block can wake an earlier block.
                    done = false;
                    info!("{name} EOF, exiting");
                }
            }
            if done {
                break;
            }
            if all_idle {
                let idle_sleep = std::time::Duration::from_millis(10);
                trace!("No output or consumption from any block. Sleeping a bit.");
                sleep(idle_sleep);
            }
        }
        self.spent_time = Some(st.elapsed());
        self.spent_cpu_time = Some(get_cpu_time() - start_run_cpu);
        for line in self
            .generate_stats()
            .expect("failed to generate stats after run")
            .split('\n')
        {
            if !line.is_empty() {
                info!("{line}");
            }
        }
        Ok(())
    }
}

impl GraphStats for Graph {
    fn generate_stats(&self) -> Option<String> {
        let elapsed = self.spent_time?;
        let elapsed_cpu = self.spent_cpu_time?.as_secs_f64();
        if self.blocks.is_empty() {
            return Some("No blocks\n".to_string());
        }
        let total = self
            .times
            .iter()
            .copied()
            .sum::<std::time::Duration>()
            .as_secs_f64();
        let block_cpu = self
            .cpu_times
            .iter()
            .copied()
            .sum::<std::time::Duration>()
            .as_secs_f64();
        let ml = self.block_names.iter().map(String::len).max().unwrap(); // unwrap: can only fail if block list is empty.
        let ml = std::cmp::max(ml, "Elapsed seconds".len());
        let elapsed = elapsed.as_secs_f64();

        let dashes = "-".repeat(ml + 46) + "\n";
        let (secw, secd) = (10, 3);
        let (pw, pd) = (7, 2);

        let mut s: String = format!(
            "{:<width$}    Seconds  Percent    CPU sec     CPU%   Mul\n",
            "Block name",
            width = ml
        );
        s.push_str(&dashes);
        for (n, name) in self.block_names.iter().enumerate() {
            let _ = writeln!(
                s,
                "{:<width$} {:secw$.secd$} {:>pw$.pd$}% {:secw$.secd$} {:>pw$.pd$}% {:5.1}",
                name,
                self.times[n].as_secs_f32(),
                100.0 * self.times[n].as_secs_f64() / total,
                self.cpu_times[n].as_secs_f32(),
                100.0 * self.cpu_times[n].as_secs_f64() / block_cpu,
                self.cpu_times[n].as_secs_f32() / self.times[n].as_secs_f32(),
                width = ml,
            );
        }
        s.push_str(&dashes);
        let _ = writeln!(
            s,
            "{:<width$} {total:secw$.secd$} {:>pw$.pd$}% {block_cpu:secw$.secd$} {:>pw$.pd$}% {:5.1}",
            "All blocks",
            100.0 * total / elapsed,
            100.0 * block_cpu / elapsed_cpu,
            block_cpu / elapsed,
            width = ml,
        );
        let _ = writeln!(
            s,
            "{:<width$} {:secw$.secd$} {:>pw$.pd$}% {:secw$.secd$} {:>pw$.pd$}% {:5.1}",
            "Non-block time",
            elapsed - total,
            100.0 * (elapsed - total) / elapsed,
            elapsed_cpu - block_cpu,
            100.0 * (elapsed_cpu - block_cpu) / elapsed_cpu,
            (elapsed_cpu - block_cpu) / (elapsed - total),
            width = ml,
        );
        let _ = writeln!(
            s,
            "{:<width$} {elapsed:secw$.secd$} {:>pw$.pd$}% {:secw$.secd$} {:>pw$.pd$}% {:5.1}",
            "Elapsed seconds",
            100.0,
            elapsed_cpu,
            100.0,
            elapsed_cpu / elapsed,
            width = ml,
        );
        Some(s)
    }
}

impl Default for Graph {
    fn default() -> Self {
        Self::new()
    }
}

/** A handle to be able to stop the Graph. For example when the user
presses Ctrl-C.

```
use rustradio::graph::CancellationToken;
use std::thread;

// Token normally extracted from graph.cancel_token().
let token = CancellationToken::new();

// Confirm it defaults to not cancelled.
assert!(!token.is_canceled());

// Start a thread that will cancel the token.
let tt = token.clone();
assert!(!token.is_canceled());
assert!(!tt.is_canceled());
thread::spawn(move || {
   tt.cancel();
});

// This would normally be graph.run();
while !token.is_canceled() {}
```
*/
#[derive(Clone)]
pub struct CancellationToken {
    inner: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CancellationToken {
    /// Create new cancellation token.
    #[must_use]
    pub fn new() -> Self {
        CancellationToken {
            inner: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Mark the token cancelled.
    pub fn cancel(&self) {
        self.inner.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Check if the token is cancelled.
    #[must_use]
    pub fn is_canceled(&self) -> bool {
        self.inner.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn stream_waits_use_actual_capacity() -> Result<()> {
        use crate::stream::{StreamWait, WaitOutcome, new_stream};

        let (writer, reader) = new_stream::<u32>()?;
        let capacity = reader.capacity();
        let mut state = StreamWaitState::default();
        assert_eq!(state.limit("test", &reader, capacity), capacity);
        assert!(!state.warned);
        assert_eq!(state.limit("test", &writer, 1), 1);
        let need = state.limit("test", &writer, capacity + 1);
        assert_eq!(need, capacity);
        assert!(state.warned);
        assert_eq!(writer.wait(need), WaitOutcome::Ready);

        let mut window = writer.write_buf()?;
        window.slice().fill(0);
        window.produce(capacity, &[]);
        let need = state.limit("test", &reader, usize::MAX);
        assert_eq!(need, capacity);
        assert_eq!(reader.wait(need), WaitOutcome::Ready);
        drop(writer);
        // Capping must preserve buffered input after its writer disconnects.
        assert_eq!(reader.wait(need), WaitOutcome::Ready);
        Ok(())
    }

    #[test]
    fn nocopy_input_waits_preserve_advisory_capacity() {
        use crate::stream::{StreamWait, WaitOutcome, new_nocopy_stream};

        let (writer, reader) = new_nocopy_stream::<u8>();
        let capacity = writer.wait_capacity().unwrap();
        let mut state = StreamWaitState::default();
        for _ in 0..=capacity {
            writer.push(0, []);
        }
        let need = state.limit("test", &reader, capacity + 1);
        assert_eq!(need, capacity + 1);
        assert!(!state.warned);
        assert_eq!(reader.wait(need), WaitOutcome::Ready);
        assert_eq!(state.limit("test", &writer, capacity + 1), capacity);
        assert!(state.warned);
    }

    #[cfg(not(feature = "wasm"))]
    #[test]
    fn small_test() -> Result<()> {
        use crate::Complex;
        use crate::blocks::{AddConst, FileSource, NullSink, RtlSdrDecode};
        let (src, src_out) = FileSource::new("/dev/null")?;
        let (dec, dec_out) = RtlSdrDecode::new(src_out)?;
        let (add, add_out) = AddConst::new(dec_out, Complex::new(1.1, 2.0))?;
        let sink = NullSink::new(add_out);
        let mut g = Graph::new();
        g.add(src);
        g.add(dec);
        g.add(add);
        g.add(sink);
        g.run()?;
        Ok(())
    }

    #[test]
    fn canceller() -> Result<()> {
        let cancel = CancellationToken::default();
        assert!(!cancel.is_canceled());
        cancel.cancel();
        assert!(cancel.is_canceled());
        Ok(())
    }

    #[test]
    fn default_graph() -> Result<()> {
        let g = Graph::default();
        let cancel = g.cancel_token();
        assert!(!cancel.is_canceled());
        Ok(())
    }
}
/* vim: textwidth=80
 */

#[cfg(all(test, not(feature = "wasm")))]
mod eof_tests {
    use super::*;
    /// This sink needs actual stream closure to perform its final action.
    #[derive(rustradio_macros::Block)]
    #[rustradio(crate, noeof)]
    struct ClosingSink {
        #[rustradio(in)]
        src: crate::stream::ReadStream<f32>,
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl crate::block::BlockEOF for ClosingSink {
        fn eof(&mut self) -> bool {
            false
        }
    }
    impl Block for ClosingSink {
        fn work(&mut self) -> Result<BlockRet<'_>> {
            if self.src.eof() {
                self.finished
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(BlockRet::EOF);
            }
            let input = self.src.read_buf()?;
            if input.is_empty() {
                return Ok(BlockRet::Pending);
            }
            let n = input.len();
            input.consume_discard_tags(n);
            Ok(BlockRet::Again)
        }
    }
    #[test]
    fn completed_source_closes_stream_before_graph_returns() -> Result<()> {
        let (source, stream) = crate::vector_source::VectorSource::new(vec![1.0f32])?;
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut graph = Graph::new();
        graph.add(ClosingSink {
            src: stream,
            finished: finished.clone(),
        });
        graph.add(source);
        graph.run()?;
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }
}
