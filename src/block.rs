//! RustRadio Block implementation
//!
//! Blocks are the main building blocks of rustradio. They each do one
//! thing, and you connect them together with streams to process the data.
use crate::Result;
use crate::stream::StreamWait;

/// Return type for all blocks.
///
/// This will let the scheduler know if more data could come out of this block,
/// or if it should just never bother calling it again.
pub enum BlockRet<'a> {
    /// Everything is fine, but no information about when more data could be
    /// created.
    ///
    /// The graph scheduler should feel free to call the `work` function again
    /// without waiting or sleeping.
    ///
    /// `Again` should not be returned for "polling". In other words, it should
    /// not be returned repeatedly without data being consumed or produced.
    ///
    /// Good examples of returning `Again`:
    /// * A block finished being in a state (e.g. writing headers), and does not
    ///   want to deal with restarting `work()` under the new state. Next time
    ///   `work()` is called, it'll be in a new state, so it's just temporary.
    ///   Example `AuEncode`.
    /// * Stream status is checked at the start of `work()`, so instead of
    ///   re-checking status after a `produce()`/`consume()`, it's easier
    ///   to just let the graph call `work()` again.
    ///   Examples: `RtlSdrDecode` and `FirFilter`.
    ///
    /// Importantly, in both these examples, a second `work()` call is not
    /// expected to do nothing, and just return `Again`. It'll either do useful
    /// work, or it'll properly return a status showing what it's blocked on.
    ///
    /// Bad examples of returning `Again`:
    /// * Can't be bothered identifying the stream we're waiting for.
    ///
    /// Returning `Again` indefinitely wastes CPU, and means the graph will
    /// never finish.
    Again,

    /// Block didn't produce anything this time, but has a background
    /// process that may suddenly produce.
    ///
    /// The difference between `Again` and `Pending` is that `Pending` implies
    /// to the graph runner that it's reasonable to sleep a bit before calling
    /// `work` again. And that activity on any stream won't help either way.
    ///
    /// Example: `RtlSdrSource` may not currently have any new data, but we
    /// can't control when it does.
    Pending,

    /// Signal that we're waiting for a stream. Either an input or output
    /// stream.
    ///
    /// The count is a scheduling hint. Graph runners cap waits at the stream's
    /// hard capacity and warn once per block when a request exceeds it. Blocks
    /// must handle being called with fewer samples or slots available.
    ///
    /// If a block is waiting for two streams, then pick one for this return. If
    /// in the next invocation the other stream is the one preventing progress,
    /// then return that then. Don't worry about not being able to return a
    /// single status indicating both are being waited for.
    WaitForStream(&'a dyn StreamWait, usize),

    /// Block indicates that it will never produce more input.
    ///
    /// Examples:
    /// * Reading from file, without repeating, and file reached EOF.
    /// * Reading from a `VectorSource` that reached its end.
    /// * Head block reached its max.
    EOF,
}

impl std::fmt::Debug for BlockRet<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::result::Result<(), std::fmt::Error> {
        write!(
            f,
            "{}",
            match self {
                BlockRet::Again => "Again".to_string(),
                BlockRet::Pending => "Pending".to_string(),
                BlockRet::WaitForStream(_, n) => format!("WaitForStream(_, {n})"),
                BlockRet::EOF => "EOF".to_string(),
            }
        )
    }
}

/// Provide the block name and its stream IDs.
///
/// Use `#[derive(rustradio_macros::Block)]` to generate this implementation.
/// To customize the block name, add `#[rustradio(custom_name)]` and define
/// `fn custom_name(&self) -> &str` on the block.
pub trait BlockMetadata {
    /// Name of block
    ///
    /// Not name of *instance* of block. But it may include the type. E.g.
    /// `FileSource<Float>`.
    #[must_use]
    fn block_name(&self) -> &str;

    /// IDs of the streams this block reads, including connected optional inputs.
    /// Return an empty vector when the block has no input streams.
    #[must_use]
    fn input_stream_ids(&self) -> Vec<usize>;

    /// IDs of the streams this block writes, including connected optional outputs.
    /// Return an empty vector when the block has no output streams.
    #[must_use]
    fn output_stream_ids(&self) -> Vec<usize>;
}

/// Enable asking if a block is done, and will never return any more data.
///
/// This has to be a separate trait, because often the `impl` is proc macro
/// generated, and it's not possible to re-open the same trait `impl` in Rust.
pub trait BlockEOF {
    /// Return EOF status.
    ///
    /// Mutable because if eof, the block is also responsible setting EOF on its
    /// output streams.
    #[must_use]
    fn eof(&mut self) -> bool;
}

/// Block trait. Must be implemented for all blocks.
///
/// Simpler blocks can use macros to avoid needing to implement `work()`.
pub trait Block: BlockMetadata + BlockEOF + Send {
    /// Block work function
    ///
    /// A block implementation keeps track of its own inputs and outputs.
    ///
    /// # Errors
    ///
    /// If a block work function errors, then it has failed for good. The state
    /// of the graph as a whole starts becoming meaningless, and the Graph will
    /// shut down.
    fn work(&mut self) -> Result<BlockRet<'_>>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    struct FakeWait {}

    #[async_trait::async_trait]
    impl StreamWait for FakeWait {
        fn id(&self) -> usize {
            123
        }
        fn wait(&self, _need: usize) -> crate::stream::WaitOutcome {
            crate::stream::WaitOutcome::Closed
        }
        fn wait_capacity(&self) -> Option<usize> {
            None
        }
        #[cfg(feature = "async")]
        async fn wait_async(&self, _need: usize) -> crate::stream::WaitOutcome {
            crate::stream::WaitOutcome::Closed
        }
        fn closed(&self) -> bool {
            true
        }
    }

    #[test]
    fn blockret_fmt() {
        assert_eq!(format!("{:?}", BlockRet::Again), "Again");
        assert_eq!(format!("{:?}", BlockRet::Pending), "Pending");
        assert_eq!(
            format!("{:?}", BlockRet::WaitForStream(&FakeWait {}, 1)),
            "WaitForStream(_, 1)"
        );
        assert_eq!(format!("{:?}", BlockRet::EOF), "EOF");
    }
}
/* vim: textwidth=80
 */
