//! Small native RPC adapter using the same budget-checking decoder as WebSocket.
use super::{Decoded, MAX_CONTROL, MAX_ENVELOPE, proto};
use prost::Message;
use std::marker::PhantomData;
use tonic::codegen::*;
use tonic::{Request, Response, Status};

pub(super) const RPC_PATH: &str = "/rustradio.iq.v1.IqStreaming/Stream";
pub(super) trait Envelope: Message {
    fn is_frame(&self) -> bool;
    fn recycle(self, _server: Option<&super::IqServer>, _pool: &mut Option<super::sink::SamplePool>)
    where
        Self: Sized,
    {
    }
}
impl Envelope for proto::ClientMessage {
    fn is_frame(&self) -> bool {
        matches!(self.body, Some(proto::client_message::Body::Frame(_)))
    }
}
impl Envelope for proto::ServerMessage {
    fn is_frame(&self) -> bool {
        matches!(self.body, Some(proto::server_message::Body::Frame(_)))
    }
    fn recycle(self, server: Option<&super::IqServer>, pool: &mut Option<super::sink::SamplePool>) {
        match self.body {
            Some(proto::server_message::Body::Started(started)) => {
                *pool = server.and_then(|server| {
                    started
                        .description
                        .as_ref()
                        .and_then(|desc| server.sample_pool(&desc.source_id))
                });
            }
            Some(proto::server_message::Body::Frame(proto::Frame {
                body: Some(proto::frame::Body::Chunk(chunk)),
                ..
            })) => {
                if let Some(pool) = pool {
                    pool.put(chunk.samples);
                }
            }
            _ => {}
        }
    }
}

// Use the same pre-allocation budget checks for HTTP/2 gRPC and WebSocket.
// The ordinary prost codec decodes before we can inspect raw Frame byte sizes.
pub(super) struct CheckedCodec<E, D> {
    client_decode: bool,
    server: Option<super::IqServer>,
    marker: PhantomData<(E, D)>,
}
impl<E, D> CheckedCodec<E, D> {
    pub fn new(client_decode: bool) -> Self {
        Self {
            client_decode,
            server: None,
            marker: PhantomData,
        }
    }
}
pub(super) struct Encoder<T> {
    server: Option<super::IqServer>,
    // Started selects the named sink's pool. Once encoding has copied the bytes
    // into tonic's output buffer, its sample allocation can return to that sink.
    pool: Option<super::sink::SamplePool>,
    marker: PhantomData<T>,
}
pub(super) struct Decoder<T> {
    client: bool,
    marker: PhantomData<T>,
}
impl<E: Envelope + Send + 'static, D: Message + Default + Send + 'static> tonic::codec::Codec
    for CheckedCodec<E, D>
{
    type Encode = E;
    type Decode = Decoded<D>;
    type Encoder = Encoder<E>;
    type Decoder = Decoder<D>;
    fn encoder(&mut self) -> Self::Encoder {
        Encoder {
            server: self.server.clone(),
            pool: None,
            marker: PhantomData,
        }
    }
    fn decoder(&mut self) -> Self::Decoder {
        Decoder {
            client: self.client_decode,
            marker: PhantomData,
        }
    }
}
impl<T: Envelope> tonic::codec::Encoder for Encoder<T> {
    type Item = T;
    type Error = Status;
    fn encode(&mut self, item: T, dst: &mut tonic::codec::EncodeBuf<'_>) -> Result<(), Status> {
        if item.encoded_len()
            > if item.is_frame() {
                MAX_ENVELOPE
            } else {
                MAX_CONTROL
            }
        {
            return Err(Status::resource_exhausted("IQ envelope limit"));
        }
        item.encode(dst)
            .map_err(|e| Status::internal(e.to_string()))?;
        item.recycle(self.server.as_ref(), &mut self.pool);
        Ok(())
    }
}
impl<T: Message + Default> tonic::codec::Decoder for Decoder<T> {
    type Item = Decoded<T>;
    type Error = Status;
    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Self::Item>, Status> {
        use prost::bytes::Buf;
        if src.remaining() > MAX_ENVELOPE {
            return Err(Status::resource_exhausted("IQ envelope limit"));
        }
        let bytes = src.copy_to_bytes(src.remaining());
        super::wire::decode(&bytes, self.client)
            .map(Some)
            .map_err(|e| Status::invalid_argument(e.to_string()))
    }
}
#[derive(Clone)]
pub(super) struct RpcServer(pub super::IqServer);
impl<B> Service<http::Request<B>> for RpcServer
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        struct StreamService(super::IqServer);
        impl tonic::server::StreamingService<Decoded<proto::ClientMessage>> for StreamService {
            type Response = proto::ServerMessage;
            type ResponseStream =
                tokio_stream::wrappers::ReceiverStream<Result<proto::ServerMessage, Status>>;
            type Future = BoxFuture<Response<Self::ResponseStream>, Status>;
            fn call(
                &mut self,
                request: Request<tonic::Streaming<Decoded<proto::ClientMessage>>>,
            ) -> Self::Future {
                let server = self.0.clone();
                let cancel = request
                    .extensions()
                    .get::<tokio::sync::watch::Receiver<bool>>()
                    .cloned();
                Box::pin(async move {
                    let mut input = request.into_inner();
                    let (input_tx, input_rx) = tokio::sync::mpsc::channel(1);
                    let (output_tx, output_rx) = tokio::sync::mpsc::channel(1);
                    tokio::spawn(async move {
                        let pump = tokio::spawn(async move {
                            loop {
                                let message = match input.message().await {
                                    Ok(Some(message)) => Ok(message),
                                    Ok(None) => break,
                                    Err(e) => Err(e),
                                };
                                let failed = message.is_err();
                                if input_tx.send(message).await.is_err() || failed {
                                    break;
                                }
                            }
                        });
                        let cancelled = async {
                            if let Some(mut rx) = cancel {
                                if !*rx.borrow() {
                                    let _ = rx.changed().await;
                                }
                            } else {
                                std::future::pending::<()>().await;
                            }
                        };
                        let result = tokio::select! {
                            result = server.session(input_rx, output_tx.clone()) => result,
                            _ = output_tx.closed() => Err(Status::cancelled("client disconnected")),
                            _ = cancelled => Err(Status::cancelled("server shutdown")),
                        };
                        pump.abort();
                        if let Err(status) = result {
                            super::native::failure(&output_tx, status).await;
                        }
                    });
                    Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
                        output_rx,
                    )))
                })
            }
        }
        let server = self.0.clone();
        if req.uri().path() == LIST_PATH {
            struct ListService(super::IqServer);
            impl tonic::server::UnaryService<proto::ListStreamsRequest> for ListService {
                type Response = proto::ListStreamsResponse;
                type Future = BoxFuture<Response<Self::Response>, Status>;
                fn call(&mut self, _: Request<proto::ListStreamsRequest>) -> Self::Future {
                    let catalog = self.0.catalog();
                    Box::pin(async move { Ok(Response::new(catalog)) })
                }
            }
            return Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(CatalogCodec::<
                    proto::ListStreamsResponse,
                    proto::ListStreamsRequest,
                >::default())
                .max_decoding_message_size(MAX_CONTROL)
                .max_encoding_message_size(MAX_ENVELOPE);
                Ok(grpc.unary(ListService(server), req).await)
            });
        }
        if req.uri().path() == GRAPH_PATH {
            struct GraphService(super::IqServer);
            impl tonic::server::UnaryService<proto::GetGraphRequest> for GraphService {
                type Response = proto::GetGraphResponse;
                type Future = BoxFuture<Response<Self::Response>, Status>;
                fn call(&mut self, _: Request<proto::GetGraphRequest>) -> Self::Future {
                    let graph = self.0.graph();
                    Box::pin(async move { graph.map(Response::new) })
                }
            }
            return Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(CatalogCodec::<
                    proto::GetGraphResponse,
                    proto::GetGraphRequest,
                >::default())
                .max_decoding_message_size(MAX_CONTROL)
                .max_encoding_message_size(MAX_ENVELOPE);
                Ok(grpc.unary(GraphService(server), req).await)
            });
        }
        if req.uri().path() != RPC_PATH {
            return Box::pin(async {
                Ok(http::Response::builder()
                    .status(200)
                    .header("grpc-status", "12")
                    .header("content-type", "application/grpc")
                    .body(tonic::body::Body::empty())
                    .expect("constant response"))
            });
        }
        Box::pin(async move {
            let mut codec = CheckedCodec::<proto::ServerMessage, proto::ClientMessage>::new(true);
            codec.server = Some(server.clone());
            let mut grpc = tonic::server::Grpc::new(codec)
                .max_decoding_message_size(MAX_ENVELOPE)
                .max_encoding_message_size(MAX_ENVELOPE);
            let response = grpc.streaming(StreamService(server), req).await;
            Ok(response)
        })
    }
}
impl tonic::server::NamedService for RpcServer {
    const NAME: &'static str = "rustradio.iq.v1.IqStreaming";
}

pub(super) const LIST_PATH: &str = "/rustradio.iq.v1.IqStreaming/ListStreams";

const GRAPH_PATH: &str = "/rustradio.iq.v1.IqStreaming/GetGraph";

pub(super) async fn get_graph(
    channel: tonic::transport::Channel,
) -> Result<proto::GetGraphResponse, Status> {
    let mut grpc = tonic::client::Grpc::new(channel)
        .max_decoding_message_size(MAX_ENVELOPE)
        .max_encoding_message_size(MAX_CONTROL);
    grpc.ready()
        .await
        .map_err(|e| Status::unavailable(e.to_string()))?;
    let response = grpc
        .unary(
            Request::new(proto::GetGraphRequest {}),
            http::uri::PathAndQuery::from_static(GRAPH_PATH),
            CatalogCodec::<proto::GetGraphRequest, proto::GetGraphResponse>::default(),
        )
        .await?;
    Ok(response.into_inner())
}

impl CatalogMessage for proto::GetGraphRequest {
    const SCHEMA: usize = super::wire_schema::GET_GRAPH_REQUEST;
}

impl CatalogMessage for proto::GetGraphResponse {
    const SCHEMA: usize = super::wire_schema::GET_GRAPH_RESPONSE;

    fn validate(&self) -> Result<(), Status> {
        let block_count = self.blocks.len() as u64;
        if self
            .connections
            .iter()
            .any(|edge| edge.source >= block_count || edge.target >= block_count)
        {
            return Err(Status::invalid_argument(
                "graph connection refers to an unknown block",
            ));
        }
        Ok(())
    }
}

pub(super) trait CatalogMessage: Message + Default {
    const SCHEMA: usize;
    fn validate(&self) -> Result<(), Status> {
        Ok(())
    }
}
impl CatalogMessage for proto::ListStreamsRequest {
    const SCHEMA: usize = super::wire_schema::LIST_STREAMS_REQUEST;
}
impl CatalogMessage for proto::ListStreamsResponse {
    const SCHEMA: usize = super::wire_schema::LIST_STREAMS_RESPONSE;
    fn validate(&self) -> Result<(), Status> {
        if self.streams.len() > 4096 {
            return Err(Status::resource_exhausted("IQ catalog entry limit"));
        }
        Ok(())
    }
}

// Catalogs use the same schema scan as streaming messages, with a separate byte
// limit and at most 4096 entries rather than the streaming control budget.
#[derive(Default)]
pub(super) struct CatalogCodec<E, D>(PhantomData<(E, D)>);
pub(super) struct CatalogEncoder<T>(PhantomData<T>);
pub(super) struct CatalogDecoder<T>(PhantomData<T>);
impl<E: CatalogMessage + Send + 'static, D: CatalogMessage + Send + 'static> tonic::codec::Codec
    for CatalogCodec<E, D>
{
    type Encode = E;
    type Decode = D;
    type Encoder = CatalogEncoder<E>;
    type Decoder = CatalogDecoder<D>;
    fn encoder(&mut self) -> Self::Encoder {
        CatalogEncoder(PhantomData)
    }
    fn decoder(&mut self) -> Self::Decoder {
        CatalogDecoder(PhantomData)
    }
}
impl<T: CatalogMessage> tonic::codec::Encoder for CatalogEncoder<T> {
    type Item = T;
    type Error = Status;
    fn encode(&mut self, item: T, dst: &mut tonic::codec::EncodeBuf<'_>) -> Result<(), Status> {
        if item.encoded_len() > MAX_ENVELOPE {
            return Err(Status::resource_exhausted("IQ catalog byte limit"));
        }
        item.validate()?;
        item.encode(dst)
            .map_err(|e| Status::internal(e.to_string()))
    }
}
impl<T: CatalogMessage> tonic::codec::Decoder for CatalogDecoder<T> {
    type Item = T;
    type Error = Status;
    fn decode(&mut self, src: &mut tonic::codec::DecodeBuf<'_>) -> Result<Option<T>, Status> {
        use prost::bytes::Buf;
        if src.remaining() > MAX_ENVELOPE {
            return Err(Status::resource_exhausted("IQ catalog byte limit"));
        }
        let bytes = src.copy_to_bytes(src.remaining());
        let item = super::wire::decode_catalog::<T>(&bytes, T::SCHEMA)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        item.validate()?;
        Ok(Some(item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_rejects_groups_before_prost_decode() {
        assert!(
            super::super::wire::decode_catalog::<proto::ListStreamsRequest>(
                &[0x0b, 0x0b, 0x0c, 0x0c],
                proto::ListStreamsRequest::SCHEMA
            )
            .is_err()
        );
    }

    #[test]
    fn catalog_entry_budget_is_checked_before_allocation() {
        let mut bytes = [10, 0].repeat(4096);
        let response = super::super::wire::decode_catalog::<proto::ListStreamsResponse>(
            &bytes,
            proto::ListStreamsResponse::SCHEMA,
        )
        .unwrap();
        assert_eq!(response.streams.len(), 4096);
        bytes.extend_from_slice(&[10, 0]);
        assert!(
            super::super::wire::decode_catalog::<proto::ListStreamsResponse>(
                &bytes,
                proto::ListStreamsResponse::SCHEMA
            )
            .is_err()
        );
    }
}
