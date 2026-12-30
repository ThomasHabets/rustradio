# Development notes

Also see README for things needed before 1.0.

## Ideas

* Separate sample arithmetic from serialization. A SampleCodec trait would let
  custom DSP sample types exist without implementing file/network encoding.
* Make no-copy backpressure explicit. push() (src/stream.rs:554) currently
  permits exceeding capacity. A checked `try_push()` should return the original
  item on full or closed queues. Expanding NCMap would then retain pending
  outputs; accepting iterator results could also eliminate one-item Vec
  allocations.
* Allow multiple stream readers, reducing copying and reducing the need for Tee.
 
## TODO

* Unify completion semantics across schedulers. Native Graph uses eof() ||
  closed; WasmGraph uses eof() && closed. Define the
  lifecycle contract before freezing that API.
* Fix FFT filter: split complex and float. It's too complex.
* Make Tee use Vec<dst>
* Support WaitForStream on multiple streams?
* Provide a faster path `Map::keep_tags`, to avoid Tag copying.
* Topology: include the type of the stream in the topology
