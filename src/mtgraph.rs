/*! Multithreaded version of Graph, otherwise the same as graph.rs.
 */
use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::Instant;

use crate::Result;
use log::{debug, error, info};

use crate::block::{Block, BlockRet};
use crate::graph::{CancellationToken, GraphStats};
use crate::sys::get_cpu_time;

const MIN_IDLE_SLEEP: std::time::Duration = std::time::Duration::from_millis(1);
const MAX_IDLE_SLEEP: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Default, Debug)]
struct BlockStats {
    elapsed: std::time::Duration,
    work_calls: usize,
}
/**
A graph is a thing that RustRadio runs, to let blocks "talk to each
other" via streams.

# Example

```
use rustradio::graph::{GraphBuild, GraphBuildExt, GraphRunner};
use rustradio::mtgraph::MTGraph;
use rustradio::Complex;
use rustradio::blocks::{FileSource,RtlSdrDecode,AddConst,NullSink};
let (src, prev) = FileSource::new("/dev/null")?;
let (dec, prev) = RtlSdrDecode::new(prev)?;
let (add, prev) = AddConst::new(prev, Complex::new(1.1, 2.0))?;
let sink = NullSink::new(prev);
let mut g = MTGraph::new();
g.add(src);
g.add(dec);
g.add(add);
g.add(sink);
g.run()?;
# Ok::<(), anyhow::Error>(())
```
*/
pub struct MTGraph {
    spent_time: Option<std::time::Duration>,
    spent_cpu_time: Option<std::time::Duration>,
    blocks: Vec<Box<dyn Block>>,
    cancel_token: CancellationToken,
    block_stats: BTreeMap<(usize, String), BlockStats>,
}

impl MTGraph {
    /// Create a new flowgraph.
    #[must_use]
    pub fn new() -> Self {
        Self {
            spent_time: None,
            spent_cpu_time: None,
            blocks: Vec::new(),
            block_stats: BTreeMap::new(),
            cancel_token: CancellationToken::new(),
        }
    }
}

// A panicking worker must also wake peers so joining them can finish.
struct CancelOnPanic(CancellationToken);
impl Drop for CancelOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
        }
    }
}

impl crate::graph::GraphBuild for MTGraph {
    fn add_boxed(&mut self, b: Box<dyn Block>) {
        self.blocks.push(b);
    }

    #[cfg(feature = "unstable")]
    fn topology(&self) -> Option<crate::graph::GraphTopology> {
        Some(crate::graph::GraphTopology::from_blocks(
            self.blocks.iter().map(Box::as_ref),
        ))
    }

    fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }
}

impl crate::graph::GraphRunner for MTGraph {
    fn run(&mut self) -> Result<()> {
        let st = Instant::now();
        let run_start_cpu = get_cpu_time();
        let mut threads = Vec::new();
        let mut failure = None;
        while let Some(mut b) = self.blocks.pop() {
            let cancel_token = self.cancel_token.clone();
            debug!("Starting thread {}", b.block_name());
            let th = std::thread::Builder::new()
                .name(b.block_name().to_string())
                .spawn(move || -> Result<BlockStats> {
                    let _panic_guard = CancelOnPanic(cancel_token.clone());
                    let name = b.block_name().to_string();
                    let mut idle_sleep = MIN_IDLE_SLEEP;
                    let mut stats = BlockStats::default();
                    let mut wait_state = crate::graph::StreamWaitState::default();
                    while !cancel_token.is_canceled() {
                        let st = Instant::now();
                        stats.work_calls += 1;
                        let ret = match b.work() {
                            Ok(v) => v,
                            Err(e) => {
                                error!("Block work function for {name} failed: {e}");
                                cancel_token.cancel();
                                return Err(e);
                            }
                        };
                        stats.elapsed += st.elapsed();
                        match ret {
                            BlockRet::Again => idle_sleep = MIN_IDLE_SLEEP,
                            BlockRet::EOF => {
                                break;
                            }
                            BlockRet::WaitForStream(stream, need) => {
                                let need = wait_state.limit(&name, stream, need);
                                let outcome = stream.wait(need);
                                if b.eof() || outcome == crate::stream::WaitOutcome::Closed {
                                    break;
                                }
                            }
                            BlockRet::Pending => {
                                std::thread::sleep(idle_sleep);
                                idle_sleep *= 2;
                                if idle_sleep > MAX_IDLE_SLEEP {
                                    idle_sleep = MAX_IDLE_SLEEP;
                                }
                            }
                        }
                    }
                    info!("Block {} done", b.block_name());
                    Ok(stats)
                });
            let th = match th {
                Err(x) => {
                    error!("Failed to spawn block thread: {x:?}");
                    self.cancel_token.cancel();
                    failure = Some(x.into());
                    break;
                }
                Ok(x) => x,
            };
            threads.push(th);
        }
        debug!("Joining threads");
        for (n, th) in threads.into_iter().rev().enumerate() {
            let name = th.thread().name().unwrap().to_string();
            debug!("Waiting for {name}");
            match th
                .join()
                .map_err(|e| crate::Error::msg(format!("thread {name} panicked: {e:?}")))
                .and_then(|result| result)
            {
                Ok(stats) => {
                    self.block_stats.insert((n, name), stats);
                }
                Err(e) => {
                    self.cancel_token.cancel();
                    if failure.is_none() {
                        failure = Some(e);
                    }
                }
            }
        }
        // All workers (and their audio/SDR/PTT resources) must be gone before
        // a caller can start another graph, including when one worker failed.
        if let Some(error) = failure {
            return Err(error);
        }

        self.spent_time = Some(st.elapsed());
        self.spent_cpu_time = Some(get_cpu_time() - run_start_cpu);
        for line in self.generate_stats().expect("can't happen").split('\n') {
            if !line.is_empty() {
                info!("{line}");
            }
        }
        Ok(())
    }
}

impl GraphStats for MTGraph {
    /// Return a string with stats about where time went.
    ///
    /// `MTGraph` can't measure per block CPU time, since rayon and other block
    /// threading is not measurable.
    fn generate_stats(&self) -> Option<String> {
        let elapsed = self.spent_time?.as_secs_f64();
        let elapsed_cpu = self.spent_cpu_time?.as_secs_f64();
        if self.block_stats.is_empty() {
            return Some("No blocks\n".to_string());
        }
        let total = self
            .block_stats
            .values()
            .map(|b| b.elapsed)
            .sum::<std::time::Duration>()
            .as_secs_f64();
        let names: Vec<String> = self
            .block_stats
            .keys()
            .map(|(n, name)| format!("{name}/{n}"))
            .collect();
        let ml = names.iter().map(std::string::String::len).max().unwrap(); // unwrap: can only fail if block list is empty.
        let ml = std::cmp::max(ml, "Elapsed seconds".len());

        let dashes = "-".repeat(ml + 52) + "\n";
        let (secw, secd) = (10, 3);
        let (pw, pd) = (7, 2);

        let mut s: String = format!(
            "{:<width$}    Seconds  Percent     CPU sec   CPU%    Mul  Work\n",
            "Block name",
            width = ml
        );
        s.push_str(&dashes);
        for (n, stats) in self.block_stats.values().enumerate() {
            let tt = stats.elapsed;
            let name = &names[n];
            let _ = writeln!(
                s,
                "{name:<width$} {:secw$.secd$} {:>pw$.pd$}%                         {:7}",
                tt.as_secs_f32(),
                100.0 * tt.as_secs_f64() / total,
                stats.work_calls,
                width = ml,
            );
        }
        s.push_str(&dashes);
        let _ = writeln!(
            s,
            "{:<width$} {total:secw$.secd$} {:>pw$.pd$}%",
            "All blocks",
            100.0 * total / elapsed,
            width = ml,
        );
        // This is nonsetse data at the moment. Skip it.
        let _ = writeln!(
            s,
            "{:<width$} {:secw$.secd$} {:>pw$.pd$}%",
            "Non-block time",
            elapsed - total,
            100.0 * (elapsed - total) / elapsed,
            width = ml,
        );
        let _ = writeln!(
            s,
            "{:<width$} {elapsed:secw$.secd$} {:>pw$.pd$}% {elapsed_cpu:secw$.secd$} {:>pw$.pd$}% {:5.1}",
            "Elapsed seconds",
            100.0,
            100.0,
            elapsed_cpu / elapsed,
            width = ml,
        );
        Some(s)
    }
}

impl Default for MTGraph {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::graph::{GraphBuild, GraphBuildExt, GraphRunner};
    use crate::stream::{Tag, TagValue};
    use crate::tests::assert_almost_equal_complex;
    use crate::{Complex, Float};

    #[test]
    fn failures_join_all_workers_before_returning() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(rustradio_macros::Block)]
        #[rustradio(crate, noeof)]
        struct Worker {
            failure: Option<bool>,
            started: bool,
            barrier: Arc<Barrier>,
            released: Option<Arc<AtomicBool>>,
        }
        impl crate::block::BlockEOF for Worker {
            fn eof(&mut self) -> bool {
                false
            }
        }
        impl Block for Worker {
            fn work(&mut self) -> Result<BlockRet<'_>> {
                if !self.started {
                    self.started = true;
                    self.barrier.wait();
                }
                match self.failure {
                    Some(true) => panic!("simulated worker panic"),
                    Some(false) => Err(crate::Error::msg("simulated worker error")),
                    None => Ok(BlockRet::Pending),
                }
            }
        }
        impl Drop for Worker {
            fn drop(&mut self) {
                if let Some(released) = &self.released {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    released.store(true, Ordering::SeqCst);
                }
            }
        }
        for panic in [false, true] {
            let mut graph = MTGraph::new();
            let barrier = Arc::new(Barrier::new(2));
            let released = Arc::new(AtomicBool::new(false));
            graph.add(Worker {
                failure: Some(panic),
                started: false,
                barrier: barrier.clone(),
                released: None,
            });
            graph.add(Worker {
                failure: None,
                started: false,
                barrier,
                released: Some(released.clone()),
            });
            assert!(graph.run().is_err());
            assert!(released.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn small_test() -> Result<()> {
        use crate::blocks::{AddConst, FloatToComplex, VectorSink, VectorSource, add_const};
        let (src1, src1_out) = VectorSource::new(vec![2.0 as Float])?;
        let (src2, src2_out) = VectorSource::new(vec![-1.0 as Float])?;
        let (conv, conv_out) = FloatToComplex::new(src1_out, src2_out)?;
        let (add1, add1_out) = AddConst::new(conv_out, Complex::new(1.1, 2.0))?;
        let (add2, add2_out) = add_const(add1_out, Complex::new(1.3, -10.0))?;
        let sink = VectorSink::new(add2_out, 100);
        let hook = sink.hook();
        let mut g = MTGraph::new();
        g.add(src1);
        g.add(src2);
        g.add(conv);
        g.add(add1);
        g.add(add2);
        g.add(sink);
        g.run()?;
        assert_almost_equal_complex(hook.data().samples(), &[Complex::new(4.4, -9.0)]);
        assert_eq!(
            hook.data().tags(),
            &[
                Tag::new(0, "VectorSource::start", TagValue::Bool(true)),
                Tag::new(0, "VectorSource::repeat", TagValue::U64(0)),
                Tag::new(0, "VectorSource::first", TagValue::Bool(true)),
            ]
        );
        Ok(())
    }

    #[test]
    fn default_graph() -> Result<()> {
        let g = MTGraph::default();
        let cancel = g.cancel_token();
        assert!(!cancel.is_canceled());
        Ok(())
    }
}
/* vim: textwidth=80
 */
