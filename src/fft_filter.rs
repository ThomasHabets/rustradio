//! FFT filter. Like a FIR filter, but more efficient when there are many taps.
//!
//! Backend can be the rustfft crate, or FFTW, if the `fftw` feature is enabled.
//! FFTW is a little bit faster, but requires the system library as a
//! dependency.
//!
//! ## Further reading:
//! * <https://en.wikipedia.org/wiki/Fast_Fourier_transform>
//! * <https://en.wikipedia.org/wiki/Overlap%E2%80%93add_method>
use crate::Result;
use log::trace;

#[allow(unused_imports)]
use crate::AlgebraicMul;
use crate::block::{Block, BlockRet};
use crate::stream::{ReadStream, Tag, WriteStream};
use crate::{AlgebraicAdd, Complex, Float};

/// FFT engine.
///
/// This can be either RustFFT, a pure Rust dependency, or FFTW, an external
/// standard implementation written in C.
///
/// FFTW is a little bit faster.
pub trait Engine: Send {
    /// Run an FFT round in place. Input and output must be exactly the size
    /// of the FFT, which is twice the next power of two of [`Self::tap_len`].
    ///
    /// Returns an error for an invalid input length or a backend failure.
    /// After an error, the input and engine state are unspecified and the
    /// graph must stop processing this block.
    fn run(&mut self, i: &mut [Complex]) -> Result<()>;

    /// Return the number of taps used.
    ///
    /// This is just so that we don't have to keep track of both the engine and the original tap
    /// len.
    #[must_use]
    fn tap_len(&self) -> usize;
}

fn calc_fft_size(from: usize) -> Result<usize> {
    if from == 0 {
        return Err(crate::Error::msg("FFT filter taps must be nonempty"));
    }
    from.checked_next_power_of_two()
        .and_then(|size| size.checked_mul(2))
        .ok_or_else(|| crate::Error::msg("FFT filter size overflow"))
}

#[cfg(feature = "fftw")]
pub mod rr_fftw {
    use super::*;
    use fftw::plan::{C2CPlan, C2CPlan32};

    /// FFT `Engine` for FFTW.
    pub struct FftwEngine {
        tap_len: usize,
        taps_fft: Box<[Complex]>,
        fft: C2CPlan32,
        ifft: C2CPlan32,
    }

    impl FftwEngine {
        /// Create an FFTW engine from owned taps.
        ///
        /// Returns errors for empty taps, size overflow, and FFTW planning or
        /// initial tap-transform failures.
        pub fn new<T: Into<Box<[Complex]>>>(taps: T) -> Result<Self> {
            let mut taps_fft = taps.into().into_vec();
            let tap_len = taps_fft.len();
            let fft_size = calc_fft_size(taps_fft.len())?;
            // Create FFT planners.
            let mut fft: C2CPlan32 = C2CPlan::aligned(
                &[fft_size],
                fftw::types::Sign::Forward,
                fftw::types::Flag::MEASURE,
            )
            .map_err(|error| crate::Error::wrap(error, "creating forward FFTW plan"))?;
            let ifft: C2CPlan32 = C2CPlan::aligned(
                &[fft_size],
                fftw::types::Sign::Backward,
                fftw::types::Flag::MEASURE,
            )
            .map_err(|error| crate::Error::wrap(error, "creating inverse FFTW plan"))?;

            // Pre-FFT the taps.
            taps_fft.resize(fft_size, Complex::default());
            let mut tmp = taps_fft.clone();
            fft.c2c(&mut tmp, &mut taps_fft)
                .map_err(|error| crate::Error::wrap(error, "transforming FFTW filter taps"))?;

            // Normalization is actually the square root of this
            // expression, but since we'll do two FFTs we can just skip
            // the square root here and do it just once here in setup.
            {
                let f = 1.0 / taps_fft.len() as Float;
                for s in &mut taps_fft {
                    *s *= f;
                }
            }
            Ok(Self {
                fft,
                ifft,
                taps_fft: taps_fft.into_boxed_slice(),
                tap_len,
            })
        }
    }

    impl Engine for FftwEngine {
        fn run(&mut self, i: &mut [Complex]) -> Result<()> {
            let fft_size = self.taps_fft.len();
            validate_fft_input(i, fft_size)?;
            let mut tmp = vec![Complex::default(); fft_size];
            // TODO: can we find a way to do this in-place?
            self.fft
                .c2c(i, &mut tmp)
                .map_err(|error| crate::Error::wrap(error, "running forward FFTW transform"))?;
            sum_vec(&mut tmp, &self.taps_fft);
            self.ifft
                .c2c(&mut tmp, i)
                .map_err(|error| crate::Error::wrap(error, "running inverse FFTW transform"))?;
            Ok(())
        }
        fn tap_len(&self) -> usize {
            self.tap_len
        }
    }
}

pub mod rr_rustfft {
    use super::*;
    use std::sync::Arc;
    /// FFT `Engine` using crate `rustfft`.
    pub struct RustFftEngine {
        tap_len: usize,
        taps_fft: Box<[Complex]>,
        fft: Arc<dyn rustfft::Fft<Float>>,
        ifft: Arc<dyn rustfft::Fft<Float>>,
        scratch: Box<[Complex]>,
    }
    impl RustFftEngine {
        /// Create a RustFFT engine from owned taps.
        ///
        /// Returns an error for empty taps or FFT size overflow before planning.
        pub fn new<T: Into<Box<[Complex]>>>(taps: T) -> Result<Self> {
            let taps = taps.into();
            let tap_len = taps.len();
            let fft_size = calc_fft_size(taps.len())?;
            let mut planner = rustfft::FftPlanner::new();
            let fft = planner.plan_fft_forward(fft_size);
            let ifft = planner.plan_fft_inverse(fft_size);
            let mut scratch = vec![
                Complex::default();
                fft.get_inplace_scratch_len()
                    .max(ifft.get_inplace_scratch_len())
            ];
            let mut taps_fft = taps.into_vec();
            taps_fft.resize(fft_size, Complex::default());
            fft.process_with_scratch(&mut taps_fft, &mut scratch);
            // Normalization is actually the square root of this
            // expression, but since we'll do two FFTs we can just skip
            // the square root here and do it just once here in setup.
            {
                let f = 1.0 / taps_fft.len() as Float;
                for s in &mut taps_fft {
                    *s *= f;
                }
            }
            Ok(Self {
                fft,
                ifft,
                scratch: scratch.into_boxed_slice(),
                taps_fft: taps_fft.into_boxed_slice(),
                tap_len,
            })
        }
    }
    impl Engine for RustFftEngine {
        fn run(&mut self, i: &mut [Complex]) -> Result<()> {
            validate_fft_input(i, self.taps_fft.len())?;
            self.fft.process_with_scratch(i, &mut self.scratch);
            sum_vec(i, &self.taps_fft);
            self.ifft.process_with_scratch(i, &mut self.scratch);
            Ok(())
        }
        fn tap_len(&self) -> usize {
            self.tap_len
        }
    }
}

fn validate_fft_input(input: &[Complex], size: usize) -> Result<()> {
    if input.len() != size {
        return Err(crate::Error::msg(format!(
            "FFT filter expected {size} samples, got {}",
            input.len()
        )));
    }
    Ok(())
}

/// FFT filter. Like a FIR filter, but more efficient when there are many taps.
/// ```
/// use rustradio::{Complex, Float};
/// use rustradio::graph::Graph;
/// use rustradio::fir::low_pass_complex;
/// use rustradio::blocks::{ConstantSource, FftFilter, NullSink};
///
/// let mut graph = Graph::new();
///
/// // Create taps for a 100kHz low pass filter with 1kHz transition
/// // width.
/// let samp_rate: Float = 1_000_000.0;
/// let taps = low_pass_complex(samp_rate, 100_000.0, 1000.0, rustradio::window::WindowType::Hamming).unwrap();
///
/// // Set up dummy source and sink.
/// let (src, src_out) = ConstantSource::new(Complex::new(0.0,0.0)).unwrap();
///
/// // Create and connect fft.
/// let (fft, fft_out) = FftFilter::new(src_out, taps).unwrap();
///
/// // Set up dummy sink.
/// let sink = NullSink::new(fft_out);
/// ```
///
/// ## Further reading:
/// * <https://en.wikipedia.org/wiki/Fast_Fourier_transform>
/// * <https://en.wikipedia.org/wiki/Overlap%E2%80%93add_method>
#[derive(rustradio_macros::Block)]
#[rustradio(crate)]
pub struct FftFilter<T: Engine> {
    buf: Vec<Complex>,
    tags: Vec<Tag>,
    nsamples: usize,
    fft_size: usize,
    tail: Box<[Complex]>,
    engine: T,
    #[rustradio(in)]
    src: ReadStream<Complex>,
    #[rustradio(out, sample_rate = "self.src.sample_rate()")]
    dst: WriteStream<Complex>,
}

#[cfg(feature = "fftw")]
impl FftFilter<rr_fftw::FftwEngine> {
    /// Create a new FftFilter block, selecting the best FFT engine.
    ///
    /// "Best" is assumed to be FFTW, if the `fftw` feature is enabled.
    /// Otherwise it's RustFFT.
    pub fn new<T: Into<Box<[Complex]>>>(
        src: ReadStream<Complex>,
        taps: T,
    ) -> crate::Result<(Self, ReadStream<Complex>)> {
        trace!("FftFilter: defaulting to FFTW");
        let engine = rr_fftw::FftwEngine::new(taps)?;
        Self::new_engine(src, engine)
    }
}

#[cfg(not(feature = "fftw"))]
impl FftFilter<rr_rustfft::RustFftEngine> {
    /// Create a new `FftFilter` block, selecting the best FFT engine.
    ///
    /// "Best" is assumed to be FFTW, if the `fftw` feature is enabled.
    /// Otherwise it's RustFFT.
    pub fn new<T: Into<Box<[Complex]>>>(
        src: ReadStream<Complex>,
        taps: T,
    ) -> crate::Result<(Self, ReadStream<Complex>)> {
        trace!("FftFilter: defaulting to RustFFT");
        let engine = rr_rustfft::RustFftEngine::new(taps)?;
        Self::new_engine(src, engine)
    }
}
impl<T: Engine> FftFilter<T> {
    /// Create an FFT filter with the supplied engine.
    ///
    /// Returns an error for an empty or overflowing tap count, a batch larger
    /// than output capacity, or stream allocation failure.
    pub fn new_engine(src: ReadStream<Complex>, engine: T) -> Result<(Self, ReadStream<Complex>)> {
        // Set up FFT / batch size.
        let fft_size = calc_fft_size(engine.tap_len())?;
        let nsamples = fft_size - engine.tap_len();
        let (dst, dr) = crate::stream::new_stream()?;
        // Each round needs one contiguous output window of this many samples.
        // Larger batches would wait for space that the output can never provide.
        if nsamples > dr.capacity() {
            return Err(crate::Error::msg(
                "FFT filter batch exceeds output stream capacity",
            ));
        }

        Ok((
            Self {
                src,
                dst,
                fft_size,
                tail: vec![Complex::default(); engine.tap_len()].into_boxed_slice(),
                engine,
                buf: Vec::with_capacity(fft_size),
                tags: Vec::new(),
                nsamples,
            }
            .with_output_metadata(),
            dr,
        ))
    }
}

#[inline]
fn sum_vec(left: &mut [Complex], right: &[Complex]) {
    #[cfg(feature = "volk")]
    volk::volk_32fc_x2_multiply_32fc_inplace(left, right);
    #[cfg(not(feature = "volk"))]
    left.iter_mut()
        .zip(right.iter())
        .for_each(|(x, y)| *x = x.algebraic_mul(*y));
}

impl<T: Engine> Block for FftFilter<T> {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        let mut output = self.dst.write_buf()?;
        if output.len() < self.nsamples {
            return Ok(BlockRet::WaitForStream(&self.dst, self.nsamples));
        }
        // Keep one snapshot for all FFT rounds that fit. In particular, WASM
        // read_buf() copies the unread window, so checking it out per round
        // would repeatedly copy the unprocessed suffix.
        let input = self.src.read_buf()?;
        let buffered = self.buf.len();
        let mut consumed = 0;
        let mut produced = 0;
        let output_len = output.len();
        let wait_for_output;
        loop {
            if output_len - produced < self.nsamples {
                wait_for_output = true;
                break;
            }
            let add = (input.len() - consumed).min(self.nsamples - self.buf.len());
            self.buf
                .extend_from_slice(&input.slice()[consumed..consumed + add]);
            consumed += add;
            if self.buf.len() < self.nsamples {
                wait_for_output = false;
                break;
            }

            self.buf.resize(self.fft_size, Complex::default());
            self.engine.run(&mut self.buf)?;

            // Add overlapping tail.
            for (i, t) in self.tail.iter().enumerate() {
                self.buf[i] = self.buf[i].algebraic_add(*t);
            }
            output.slice()[produced..produced + self.nsamples]
                .copy_from_slice(&self.buf[..self.nsamples]);

            produced += self.nsamples;

            self.tail
                .copy_from_slice(&self.buf[self.nsamples..self.fft_size]);
            self.buf.clear();
        }
        // Previous partial-round tags precede all newly consumed tags.
        let mut output_tags = if produced == 0 {
            Vec::new()
        } else {
            std::mem::take(&mut self.tags)
        };
        for mut tag in input.consume(consumed) {
            let pos = buffered + tag.pos();
            if pos < produced {
                tag.set_pos(pos);
                output_tags.push(tag);
            } else {
                tag.set_pos(pos - produced);
                self.tags.push(tag);
            }
        }
        output.produce(produced, output_tags);
        Ok(if wait_for_output {
            BlockRet::WaitForStream(&self.dst, self.nsamples)
        } else {
            BlockRet::WaitForStream(&self.src, self.nsamples - self.buf.len())
        })
    }
}

/// FFT filter for float values.
///
/// Processes real samples with overlap-add using an FFT engine.
#[derive(rustradio_macros::Block)]
#[rustradio(crate)]
pub struct FftFilterFloat<T: Engine> {
    buf: Vec<Complex>,
    tags: Vec<Tag>,
    nsamples: usize,
    fft_size: usize,
    tail: Box<[Complex]>,
    engine: T,
    #[rustradio(in)]
    src: ReadStream<Float>,
    #[rustradio(out, sample_rate = "self.src.sample_rate()")]
    dst: WriteStream<Float>,
}

#[cfg(feature = "fftw")]
impl FftFilterFloat<rr_fftw::FftwEngine> {
    /// Create a new FftFilterFloat block, selecting the best FFT engine.
    ///
    /// "Best" is assumed to be FFTW, if the `fftw` feature is enabled.
    /// Otherwise it's RustFFT.
    pub fn new(src: ReadStream<Float>, taps: &[Float]) -> crate::Result<(Self, ReadStream<Float>)> {
        let taps: Vec<_> = taps.iter().map(|&f| Complex::new(f, 0.0)).collect();
        let engine = rr_fftw::FftwEngine::new(taps)?;
        Self::new_engine(src, engine)
    }
}

#[cfg(not(feature = "fftw"))]
impl FftFilterFloat<rr_rustfft::RustFftEngine> {
    /// Create a new `FftFilterFloat` block, selecting the best FFT engine.
    ///
    /// "Best" is assumed to be FFTW, if the `fftw` feature is enabled.
    /// Otherwise it's RustFFT.
    pub fn new(src: ReadStream<Float>, taps: &[Float]) -> crate::Result<(Self, ReadStream<Float>)> {
        let taps: Vec<_> = taps.iter().map(|&f| Complex::new(f, 0.0)).collect();
        let engine = rr_rustfft::RustFftEngine::new(taps)?;
        Self::new_engine(src, engine)
    }
}

impl<T: Engine> FftFilterFloat<T> {
    /// Create a new `FftFilterFloat` block.
    ///
    /// Use `new()` if to make your application code engine agnostic.
    pub fn new_engine(src: ReadStream<Float>, engine: T) -> Result<(Self, ReadStream<Float>)> {
        let tap_len = engine.tap_len();
        let fft_size = calc_fft_size(tap_len)?;
        let nsamples = fft_size - tap_len;
        let (dst, dr) = crate::stream::new_stream()?;
        if nsamples > dr.capacity() {
            return Err(crate::Error::msg(
                "FFT filter batch exceeds output stream capacity",
            ));
        }
        let block = Self {
            src,
            dst,
            fft_size,
            nsamples,
            engine,
            buf: Vec::with_capacity(fft_size),
            tail: vec![Complex::default(); tap_len].into_boxed_slice(),
            tags: Vec::new(),
        }
        .with_output_metadata();
        Ok((block, dr))
    }
}

impl<T: Engine> Block for FftFilterFloat<T> {
    fn work(&mut self) -> Result<BlockRet<'_>> {
        let mut output = self.dst.write_buf()?;
        if output.len() < self.nsamples {
            return Ok(BlockRet::WaitForStream(&self.dst, self.nsamples));
        }
        // Keep one snapshot for all FFT rounds that fit. In particular, WASM
        // read_buf() copies the unread window, so checking it out per round
        // would repeatedly copy the unprocessed suffix.
        let input = self.src.read_buf()?;
        let buffered = self.buf.len();
        let mut consumed = 0;
        let mut produced = 0;
        let output_len = output.len();
        let wait_for_output;
        loop {
            if output_len - produced < self.nsamples {
                wait_for_output = true;
                break;
            }
            let add = (input.len() - consumed).min(self.nsamples - self.buf.len());
            self.buf.extend(
                input.slice()[consumed..consumed + add]
                    .iter()
                    .map(|&sample| Complex::new(sample, 0.0)),
            );
            consumed += add;
            if self.buf.len() < self.nsamples {
                wait_for_output = false;
                break;
            }

            self.buf.resize(self.fft_size, Complex::default());
            self.engine.run(&mut self.buf)?;

            // Add overlapping tail.
            for (i, t) in self.tail.iter().enumerate() {
                self.buf[i] = self.buf[i].algebraic_add(*t);
            }
            for (dst, sample) in output.slice()[produced..produced + self.nsamples]
                .iter_mut()
                .zip(&self.buf[..self.nsamples])
            {
                *dst = sample.re;
            }

            produced += self.nsamples;

            self.tail
                .copy_from_slice(&self.buf[self.nsamples..self.fft_size]);
            self.buf.clear();
        }
        // Previous partial-round tags precede all newly consumed tags.
        let mut output_tags = if produced == 0 {
            Vec::new()
        } else {
            std::mem::take(&mut self.tags)
        };
        for mut tag in input.consume(consumed) {
            let pos = buffered + tag.pos();
            if pos < produced {
                tag.set_pos(pos);
                output_tags.push(tag);
            } else {
                tag.set_pos(pos - produced);
                self.tags.push(tag);
            }
        }
        output.produce(produced, output_tags);
        Ok(if wait_for_output {
            BlockRet::WaitForStream(&self.dst, self.nsamples)
        } else {
            BlockRet::WaitForStream(&self.src, self.nsamples - self.buf.len())
        })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[test]
    fn rejects_empty_taps_and_overflow_before_planning() {
        assert!(calc_fft_size(0).is_err());
        assert!(calc_fft_size(usize::MAX).is_err());
        assert!(calc_fft_size(usize::MAX / 2 + 1).is_err());
        assert!(rr_rustfft::RustFftEngine::new(Vec::<Complex>::new()).is_err());
        #[cfg(feature = "fftw")]
        assert!(rr_fftw::FftwEngine::new(Vec::<Complex>::new()).is_err());
        assert!(FftFilter::new(ReadStream::from_slice(&[]), Vec::<Complex>::new()).is_err());
        assert!(FftFilterFloat::new(ReadStream::from_slice(&[]), &[]).is_err());
    }

    #[test]
    fn rejects_invalid_custom_engine_layouts() {
        struct Layout(usize);
        impl Engine for Layout {
            fn tap_len(&self) -> usize {
                self.0
            }
            fn run(&mut self, _: &mut [Complex]) -> Result<()> {
                panic!("invalid engine must not run");
            }
        }
        for size in [0, usize::MAX, crate::stream::DEFAULT_STREAM_SIZE] {
            assert!(FftFilter::new_engine(ReadStream::from_slice(&[]), Layout(size)).is_err());
            assert!(FftFilterFloat::new_engine(ReadStream::from_slice(&[]), Layout(size)).is_err());
        }
    }

    use super::*;
    use crate::blocks::{Head, SignalSourceComplex, VectorSource};
    use crate::fir::low_pass_complex;
    use crate::stream::TagValue;
    use crate::window::WindowType;

    fn check_engine_processing(mut engine: impl Engine) -> Result<()> {
        let expected = [Complex::new(2.0, 3.0), Complex::new(4.0, -2.0)];
        for size in [0, 1, 3, 4] {
            let mut input = vec![Complex::default(); size];
            assert!(engine.run(&mut input).is_err());
        }
        let mut input = expected;
        engine.run(&mut input)?;
        for (actual, expected) in input.iter().zip(expected) {
            assert!((*actual - expected).norm() < 0.0001);
        }
        Ok(())
    }

    #[test]
    fn rustfft_engine_reports_invalid_lengths() -> Result<()> {
        check_engine_processing(rr_rustfft::RustFftEngine::new([Complex::new(1.0, 0.0)])?)
    }

    #[cfg(feature = "fftw")]
    #[test]
    fn fftw_engine_reports_invalid_lengths() -> Result<()> {
        check_engine_processing(rr_fftw::FftwEngine::new([Complex::new(1.0, 0.0)])?)
    }

    #[test]
    fn engine_failure_is_reported_without_publishing_output() -> Result<()> {
        struct FailingEngine;
        impl Engine for FailingEngine {
            fn tap_len(&self) -> usize {
                1
            }
            fn run(&mut self, _: &mut [Complex]) -> Result<()> {
                Err(crate::Error::msg("test FFT backend failure"))
            }
        }
        let (mut float, out) =
            FftFilterFloat::new_engine(ReadStream::from_slice(&[1.0]), FailingEngine)?;
        assert!(
            float
                .work()
                .unwrap_err()
                .to_string()
                .contains("test FFT backend failure")
        );
        assert!(out.read_buf()?.is_empty());

        let make_filter =
            || FftFilter::new_engine(ReadStream::from_slice(&[Complex::default()]), FailingEngine);
        let (mut filter, out) = make_filter()?;
        let error = filter.work().unwrap_err();
        assert!(error.to_string().contains("test FFT backend failure"));
        assert!(out.read_buf()?.is_empty());
        #[cfg(not(feature = "wasm"))]
        {
            use crate::graph::{Graph, GraphBuildExt, GraphRunner};
            let (filter, out) = make_filter()?;
            let mut graph = Graph::new();
            graph.add(filter);
            let error = graph.run().unwrap_err();
            assert!(error.to_string().contains("test FFT backend failure"));
            assert!(out.read_buf()?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn filter_a_signal() -> Result<()> {
        // Set up parameters.
        let samp_rate = 8_000.0;
        let signal = 3000.0;
        let amplitude = 1.0;
        let cutoff = 1000.0;
        let twidth = 100.0;

        // Create blocks.
        let (mut src, o) = SignalSourceComplex::new(samp_rate, signal, amplitude)?;
        let (mut head, o) = Head::new(o, samp_rate as u64)?;
        let taps = low_pass_complex(samp_rate, cutoff, twidth, WindowType::Hamming).unwrap();
        let taps_len = taps.len();
        let (mut fft, out) = FftFilter::new(o, taps)?;

        // Generate a bunch of samples from signal generator.
        let mut total = 0;
        loop {
            src.work()?;
            head.work()?;
            // Filter the stream.
            fft.work()?;
            let out = out.read_buf()?;
            let tags = out.tags().cloned().collect::<Vec<_>>();
            let out = out
                .iter()
                .skip(taps_len) // I get garbage in the beginning.
                .copied()
                .collect::<Vec<Complex>>();
            // write_vec("bleh.txt", &out)?;

            total += out.len();
            let m = out
                .iter()
                .map(|x| x.norm_sqr().sqrt())
                .max_by(|a, b| a.total_cmp(b))
                .unwrap();
            assert!(
                (0.0..0.0002).contains(&m),
                "Signal insufficiently suppressed. Got magnitude {m}"
            );
            assert_eq!(tags, &[]);
            if total >= samp_rate as usize {
                break;
            }
        }
        Ok(())
    }

    #[test]
    fn tag_propagation() -> Result<()> {
        // Create blocks.
        let (mut src, o) = VectorSource::builder(vec![Complex::default(); 1024])
            .repeat(crate::Repeat::finite(2))
            .build()?;
        let (mut fft, out) = FftFilter::new(o, [Complex::default()])?;
        src.work()?;
        src.work()?;
        fft.work()?;
        let out = out.read_buf()?;
        let tags = out.tags().cloned().collect::<Vec<_>>();
        assert_eq!(
            tags,
            &[
                Tag::new(0, "VectorSource::start", TagValue::Bool(true)),
                Tag::new(0, "VectorSource::repeat", TagValue::U64(0)),
                Tag::new(0, "VectorSource::first", TagValue::Bool(true)),
                Tag::new(1024, "VectorSource::start", TagValue::Bool(true)),
                Tag::new(1024, "VectorSource::repeat", TagValue::U64(1)),
            ]
        );
        assert_eq!(out.len(), 2048);
        Ok(())
    }

    #[test]
    fn batched_rounds_preserve_partial_input_and_tags() -> Result<()> {
        use crate::stream::new_stream;
        let samples: Vec<_> = (0..20)
            .map(|i| Complex::new(i as Float - 7.0, i as Float * 0.25))
            .collect();
        let taps = [
            Complex::new(0.5, 0.25),
            Complex::new(-0.25, 0.5),
            Complex::new(0.125, -0.25),
        ];
        let (writer, reader) = new_stream()?;
        let input_id = reader.id();
        let (mut filter, out) = FftFilter::new(reader, taps)?;
        assert_eq!(filter.nsamples, 5);
        let all_tags = [0, 2, 3, 4, 5, 10, 15, 16, 17, 19]
            .map(|pos| Tag::new(pos, "sample", TagValue::U64(pos as u64)));
        let mut actual = Vec::new();
        let mut actual_tags = Vec::new();
        // First retain an incomplete round; then run three rounds and retain
        // another partial round; finally complete it in a subsequent call.
        for (start, end, expected_output, need) in [(0, 3, 0, 2), (3, 17, 15, 3), (17, 20, 5, 5)] {
            let tags: Vec<_> = all_tags
                .iter()
                .filter(|tag| (start..end).contains(&tag.pos()))
                .cloned()
                .map(|mut tag| {
                    tag.set_pos(tag.pos() - start);
                    tag
                })
                .collect();
            let mut window = writer.write_buf()?;
            window.fill_from_slice(&samples[start..end]);
            window.produce(end - start, &tags);
            assert!(matches!(filter.work()?, BlockRet::WaitForStream(stream, n)
                if stream.id() == input_id && n == need));
            let window = out.read_buf()?;
            let tags = window.tags().cloned().collect::<Vec<_>>();
            assert_eq!(window.len(), expected_output);
            actual_tags.extend(tags.into_iter().map(|mut tag| {
                tag.set_pos(tag.pos() + actual.len());
                tag
            }));
            actual.extend_from_slice(window.slice());
            window.consume_discard_tags(expected_output);
        }
        assert_eq!(actual_tags, all_tags);
        for (i, value) in actual.iter().enumerate() {
            let expected: Complex = taps
                .iter()
                .enumerate()
                .filter(|(j, _)| *j <= i)
                .map(|(j, tap)| samples[i - j] * tap)
                .sum();
            assert!(
                (*value - expected).norm() < 0.0001,
                "sample {i}: {value} != {expected}"
            );
        }
        Ok(())
    }

    #[test]
    fn batched_rounds_respect_output_backpressure() -> Result<()> {
        use crate::stream::new_stream;
        let samples: Vec<_> = (0..17).map(|i| Complex::new(i as Float, 0.0)).collect();
        let (writer, reader) = new_stream()?;
        let input_id = reader.id();
        let (mut filter, out) = FftFilter::new(
            reader,
            [
                Complex::new(1.0, 0.0),
                Complex::default(),
                Complex::default(),
            ],
        )?;
        let output_id = out.id();
        let mut window = writer.write_buf()?;
        window.fill_from_slice(&samples);
        window.produce(
            samples.len(),
            &[
                Tag::new(9, "before", TagValue::Bool(true)),
                Tag::new(10, "after", TagValue::Bool(true)),
                Tag::new(16, "partial", TagValue::Bool(true)),
            ],
        );
        let mut window = filter.dst.write_buf()?;
        let prefix = window.len() - 12;
        window.slice()[..prefix].fill(Complex::default());
        window.produce(prefix, &[]);
        assert!(matches!(filter.work()?, BlockRet::WaitForStream(stream, 5)
            if stream.id() == output_id));
        assert!(filter.buf.is_empty());
        let window = filter.src.read_buf()?;
        let tags = window.tags().cloned().collect::<Vec<_>>();
        assert_eq!(window.slice(), &samples[10..]);
        assert_eq!(tags[0].pos(), 0);
        drop(window);
        let window = out.read_buf()?;
        let tags = window.tags().cloned().collect::<Vec<_>>();
        assert_eq!(window.len(), prefix + 10);
        for (actual, expected) in window.slice()[prefix..].iter().zip(&samples[..10]) {
            assert!((*actual - *expected).norm() < 0.0001);
        }
        assert_eq!(tags, [Tag::new(prefix + 9, "before", TagValue::Bool(true))]);
        window.consume_discard_tags(prefix + 10);
        assert!(matches!(filter.work()?, BlockRet::WaitForStream(stream, 3)
            if stream.id() == input_id));
        let window = out.read_buf()?;
        let tags = window.tags().cloned().collect::<Vec<_>>();
        assert_eq!(window.len(), 5);
        assert_eq!(tags, [Tag::new(0, "after", TagValue::Bool(true))]);
        assert_eq!(filter.buf, samples[15..]);
        assert_eq!(filter.tags, [Tag::new(1, "partial", TagValue::Bool(true))]);
        Ok(())
    }

    #[test]
    fn float_batched_rounds_preserve_partial_input_and_tags() -> Result<()> {
        use crate::stream::new_stream;
        let samples: Vec<_> = (0..20).map(|i| i as Float - 7.0).collect();
        let taps = [0.5, -0.25, 0.125];
        let (writer, reader) = new_stream()?;
        let input_id = reader.id();
        let (mut filter, out) = FftFilterFloat::new(reader, &taps)?;
        assert_eq!(filter.nsamples, 5);
        let all_tags = [0, 2, 3, 4, 5, 10, 15, 16, 17, 19]
            .map(|pos| Tag::new(pos, "sample", TagValue::U64(pos as u64)));
        let mut actual = Vec::new();
        let mut actual_tags = Vec::new();
        // First retain an incomplete round; then run three rounds and retain
        // another partial round; finally complete it in a subsequent call.
        for (start, end, expected_output, need) in [(0, 3, 0, 2), (3, 17, 15, 3), (17, 20, 5, 5)] {
            let tags: Vec<_> = all_tags
                .iter()
                .filter(|tag| (start..end).contains(&tag.pos()))
                .cloned()
                .map(|mut tag| {
                    tag.set_pos(tag.pos() - start);
                    tag
                })
                .collect();
            let mut window = writer.write_buf()?;
            window.fill_from_slice(&samples[start..end]);
            window.produce(end - start, &tags);
            assert!(matches!(filter.work()?, BlockRet::WaitForStream(stream, n)
                if stream.id() == input_id && n == need));
            let window = out.read_buf()?;
            let tags = window.tags().cloned().collect::<Vec<_>>();
            assert_eq!(window.len(), expected_output);
            actual_tags.extend(tags.into_iter().map(|mut tag| {
                tag.set_pos(tag.pos() + actual.len());
                tag
            }));
            actual.extend_from_slice(window.slice());
            window.consume_discard_tags(expected_output);
        }
        assert_eq!(actual_tags, all_tags);
        for (i, value) in actual.iter().enumerate() {
            let expected: Float = taps
                .iter()
                .enumerate()
                .filter(|(j, _)| *j <= i)
                .map(|(j, tap)| samples[i - j] * tap)
                .sum();
            assert!(
                (*value - expected).abs() < 0.0001,
                "sample {i}: {value} != {expected}"
            );
        }
        Ok(())
    }

    #[test]
    fn float_batched_rounds_respect_output_backpressure() -> Result<()> {
        use crate::stream::new_stream;
        let samples: Vec<_> = (0..17).map(|i| i as Float).collect();
        let (writer, reader) = new_stream()?;
        let input_id = reader.id();
        let (mut filter, out) = FftFilterFloat::new(reader, &[1.0, 0.0, 0.0])?;
        let output_id = out.id();
        let mut window = writer.write_buf()?;
        window.fill_from_slice(&samples);
        window.produce(
            samples.len(),
            &[
                Tag::new(9, "before", TagValue::Bool(true)),
                Tag::new(10, "after", TagValue::Bool(true)),
                Tag::new(16, "partial", TagValue::Bool(true)),
            ],
        );
        let mut window = filter.dst.write_buf()?;
        let prefix = window.len() - 12;
        window.slice()[..prefix].fill(0.0);
        window.produce(prefix, &[]);
        assert!(matches!(filter.work()?, BlockRet::WaitForStream(stream, 5)
            if stream.id() == output_id));
        assert!(filter.buf.is_empty());
        let window = filter.src.read_buf()?;
        let tags = window.tags().cloned().collect::<Vec<_>>();
        assert_eq!(window.slice(), &samples[10..]);
        assert_eq!(tags[0].pos(), 0);
        drop(window);
        let window = out.read_buf()?;
        let tags = window.tags().cloned().collect::<Vec<_>>();
        assert_eq!(window.len(), prefix + 10);
        for (actual, expected) in window.slice()[prefix..].iter().zip(&samples[..10]) {
            assert!((*actual - *expected).abs() < 0.0001);
        }
        assert_eq!(tags, [Tag::new(prefix + 9, "before", TagValue::Bool(true))]);
        window.consume_discard_tags(prefix + 10);
        assert!(matches!(filter.work()?, BlockRet::WaitForStream(stream, 3)
            if stream.id() == input_id));
        let window = out.read_buf()?;
        let tags = window.tags().cloned().collect::<Vec<_>>();
        assert_eq!(window.len(), 5);
        assert_eq!(tags, [Tag::new(0, "after", TagValue::Bool(true))]);
        assert_eq!(
            filter
                .buf
                .iter()
                .map(|sample| sample.re)
                .collect::<Vec<_>>(),
            samples[15..]
        );
        assert_eq!(filter.tags, [Tag::new(1, "partial", TagValue::Bool(true))]);
        Ok(())
    }

    #[test]
    fn work_uses_one_input_snapshot() -> Result<()> {
        use crate::stream::new_stream;
        // Simulate an upstream block producing while this batch is running.
        // The newly arrived data must remain for the next checkout/work call.
        struct ProducingEngine {
            writer: WriteStream<Complex>,
            produced: bool,
        }
        impl Engine for ProducingEngine {
            fn tap_len(&self) -> usize {
                3
            }
            fn run(&mut self, _: &mut [Complex]) -> Result<()> {
                if !self.produced {
                    let mut window = self.writer.write_buf().unwrap();
                    window.slice()[..5].fill(Complex::default());
                    window.produce(5, &[]);
                    self.produced = true;
                }
                Ok(())
            }
        }
        let (writer, reader) = new_stream()?;
        let mut window = writer.write_buf()?;
        window.slice()[..5].fill(Complex::default());
        window.produce(5, &[]);
        let (mut filter, out) = FftFilter::new_engine(
            reader,
            ProducingEngine {
                writer,
                produced: false,
            },
        )?;
        filter.work()?;
        let window = out.read_buf()?;
        assert_eq!(window.len(), 5);
        window.consume_discard_tags(5);
        filter.work()?;
        let window = out.read_buf()?;
        assert_eq!(window.len(), 5);
        Ok(())
    }

    #[allow(dead_code)]
    fn write_vec(filename: &str, v: &[Complex]) -> Result<()> {
        use std::io::BufWriter;
        use std::io::Write;
        let mut f = BufWriter::new(std::fs::File::create(filename)?);
        for s in v {
            f.write_all(format!("{} {}\n", s.re, s.im).as_bytes())?;
        }
        Ok(())
    }
}
/* vim: textwidth=80
 */
