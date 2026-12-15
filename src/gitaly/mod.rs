pub mod sidechannel;

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::sync::{mpsc, Mutex};

pub mod gitaly {
    tonic::include_proto!("gitaly");
}

use gitaly::{
    blob_service_client::BlobServiceClient,
    commit_service_client::CommitServiceClient,
    diff_service_client::DiffServiceClient,
    repository_service_client::RepositoryServiceClient,
    smart_http_service_client::SmartHttpServiceClient,
    ref_service_client::RefServiceClient,
    FindAllBranchesRequest, FindAllTagsRequest, FindCommitRequest, FindCommitsRequest,
    FindDefaultBranchNameRequest, FindLocalBranchesRequest, GetArchiveRequest, GetBlobRequest,
    GetSnapshotRequest,
    GetTreeEntriesRequest, GitCommit, InfoRefsRequest, InfoRefsResponse, LastCommitForPathRequest,
    PostReceivePackRequest, PostUploadPackRequest, PostUploadPackWithSidechannelRequest,
    RawDiffRequest, RawPatchRequest, Repository, TreeEntryRequest,
};
use tonic::transport::Channel;
use bytes::Bytes;
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};

#[derive(Debug, Clone)]
pub struct GitalyServer {
    pub address: String,
    pub token: String,
    #[allow(dead_code)]
    pub call_metadata: HashMap<String, String>,
}

/// Process-wide cache of Gitaly gRPC channels, keyed by address.
fn channel_cache() -> &'static StdMutex<HashMap<String, Channel>> {
    static CHANNELS: OnceLock<StdMutex<HashMap<String, Channel>>> = OnceLock::new();
    CHANNELS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Forward a Gitaly `InfoRefs` server stream to an `io` byte stream so the
/// advertisement can be proxied to the git client without buffering it whole.
fn stream_info_refs(
    mut stream: tonic::Streaming<InfoRefsResponse>,
    label: &'static str,
) -> ReceiverStream<Result<Bytes, io::Error>> {
    let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
    tokio::spawn(async move {
        let mut total = 0usize;
        loop {
            match stream.message().await {
                Ok(Some(chunk)) => {
                    if chunk.data.is_empty() {
                        continue;
                    }
                    total += chunk.data.len();
                    if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                        tracing::warn!("{}: client disconnected after {} bytes", label, total);
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::error!("{} stream response: {}", label, e);
                    let _ = tx
                        .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                        .await;
                    break;
                }
            }
        }
        tracing::info!("{} stream response: {} bytes", label, total);
    });
    ReceiverStream::new(rx)
}

#[derive(Debug, Clone)]
pub struct RepoInfo {
    pub storage_name: String,
    pub relative_path: String,
    pub gl_project_path: String,
    pub gl_repository: String,
}

impl RepoInfo {
    pub fn new(storage_name: &str, relative_path: &str, gl_project_path: &str, gl_repository: &str) -> Self {
        Self {
            storage_name: storage_name.to_string(),
            relative_path: relative_path.to_string(),
            gl_project_path: gl_project_path.to_string(),
            gl_repository: gl_repository.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BlobMeta {
    pub oid: String,
    pub size: i64,
    pub data: Vec<u8>,
}

/// Metadata from the first `GetBlob` message, needed to set response headers
/// before streaming the remaining chunks.
#[derive(Debug, Clone)]
pub struct BlobStreamHead {
    pub size: i64,
    pub oid: String,
    pub is_binary: bool,
    pub first_data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TreeEntryBlob {
    pub object_type: i32,
    pub oid: String,
    pub size: i64,
    pub mode: i32,
    pub data: Vec<u8>,
}

fn apply_gitaly_auth<T>(req: &mut tonic::Request<T>, token: &str) {
    if token.is_empty() {
        return;
    }
    if let Ok(val) = format!("Bearer {}", token).parse() {
        req.metadata_mut().insert("authorization", val);
    }
}

pub struct GitalyClient {
    smart_http: SmartHttpServiceClient<Channel>,
    repository: RepositoryServiceClient<Channel>,
    blob: BlobServiceClient<Channel>,
    commit: CommitServiceClient<Channel>,
    diff: DiffServiceClient<Channel>,
    refs: RefServiceClient<Channel>,
    server: GitalyServer,
}

impl GitalyClient {
    pub async fn connect(server: &GitalyServer) -> io::Result<Self> {
        let channel = Self::cached_channel(server).await?;

        Ok(Self {
            smart_http: SmartHttpServiceClient::new(channel.clone()),
            repository: RepositoryServiceClient::new(channel.clone()),
            blob: BlobServiceClient::new(channel.clone()),
            commit: CommitServiceClient::new(channel.clone()),
            diff: DiffServiceClient::new(channel.clone()),
            refs: RefServiceClient::new(channel),
            server: server.clone(),
        })
    }

    /// Reuse one tonic `Channel` per Gitaly address.
    ///
    /// Dialing a fresh channel (TCP/unix connect + HTTP/2 handshake) on every
    /// request dominated hot-path latency. A tonic `Channel` multiplexes
    /// concurrent streams and reconnects transparently, so it is safe to share.
    async fn cached_channel(server: &GitalyServer) -> io::Result<Channel> {
        if let Some(channel) = channel_cache()
            .lock()
            .unwrap()
            .get(&server.address)
            .cloned()
        {
            return Ok(channel);
        }
        let channel = Self::create_grpc_channel(server).await?;
        let mut cache = channel_cache().lock().unwrap();
        Ok(cache
            .entry(server.address.clone())
            .or_insert(channel)
            .clone())
    }

    async fn create_grpc_channel(server: &GitalyServer) -> io::Result<Channel> {
        if server.address.starts_with("unix:") {
            let path = server.address.trim_start_matches("unix:").to_string();
            tonic::transport::Endpoint::try_from("http://[::1]:1")
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?
                .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                    let path = path.clone();
                    async move {
                        let stream = tokio::net::UnixStream::connect(path).await
                            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
                        Ok::<_, io::Error>(hyper_util::rt::TokioIo::new(stream))
                    }
                }))
                .await
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))
        } else {
            tonic::transport::Endpoint::try_from(format!("http://{}", server.address))
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?
                .connect()
                .await
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))
        }
    }

    fn apply_auth<T>(&self, req: &mut tonic::Request<T>) {
        apply_gitaly_auth(req, &self.server.token);
    }

    fn build_repo(&self, repo: &RepoInfo) -> Repository {
        Repository {
            storage_name: repo.storage_name.clone(),
            relative_path: repo.relative_path.clone(),
            gl_project_path: repo.gl_project_path.clone(),
            gl_repository: repo.gl_repository.clone(),
            ..Default::default()
        }
    }

    #[allow(dead_code)]
    pub async fn info_refs_upload_pack(&mut self, repo: &RepoInfo) -> Result<Vec<u8>, tonic::Status> {
        let repository = self.build_repo(repo);
        tracing::info!(
            "Gitaly info_refs_upload_pack: storage={:?}, relative={:?}",
            repository.storage_name,
            repository.relative_path,
        );
        let mut req = tonic::Request::new(InfoRefsRequest {
            repository: Some(repository),
        });
        self.apply_auth(&mut req);
        let mut stream = self.smart_http.info_refs_upload_pack(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    #[allow(dead_code)]
    pub async fn info_refs_receive_pack(&mut self, repo: &RepoInfo) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(InfoRefsRequest {
            repository: Some(self.build_repo(repo)),
        });
        self.apply_auth(&mut req);
        let mut stream = self.smart_http.info_refs_receive_pack(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    /// Stream the `InfoRefs` advertisement for `git-upload-pack` without
    /// buffering the whole ref list in memory. Gitaly already returns the
    /// pkt-line formatted `# service=...` header and flush-pkt, so the chunks
    /// can be forwarded to the client verbatim.
    pub async fn info_refs_upload_pack_stream(
        &mut self,
        repo: &RepoInfo,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(InfoRefsRequest {
            repository: Some(self.build_repo(repo)),
        });
        self.apply_auth(&mut req);
        let stream = self.smart_http.info_refs_upload_pack(req).await?.into_inner();
        Ok(stream_info_refs(stream, "info_refs_upload_pack"))
    }

    /// Stream the `InfoRefs` advertisement for `git-receive-pack`.
    pub async fn info_refs_receive_pack_stream(
        &mut self,
        repo: &RepoInfo,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(InfoRefsRequest {
            repository: Some(self.build_repo(repo)),
        });
        self.apply_auth(&mut req);
        let stream = self.smart_http.info_refs_receive_pack(req).await?.into_inner();
        Ok(stream_info_refs(stream, "info_refs_receive_pack"))
    }

    #[allow(dead_code)]
    pub async fn post_upload_pack(
        &mut self,
        repo: &RepoInfo,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(PostUploadPackRequest {
            repository: Some(self.build_repo(repo)),
            data,
            ..Default::default()
        });
        self.apply_auth(&mut req);
        let mut stream = self.smart_http.post_upload_pack(req).await?.into_inner();
        let mut result = Vec::new();
        while let Some(chunk) = stream.message().await? {
            result.extend_from_slice(&chunk.data);
        }
        Ok(result)
    }

    /// Stream the response of Gitaly's plain `PostUploadPack` RPC.
    ///
    /// This uses the regular server-streaming gRPC call (the same API Rails'
    /// `Gitlab::GitalyClient::SmartHTTP` uses) instead of the yamux sidechannel.
    /// The upload-pack request body is small and is sent directly in the
    /// request message, so no sidechannel framing is needed, while the pack
    /// response is streamed back chunk by chunk without buffering.
    #[allow(dead_code)]
    pub async fn post_upload_pack_stream(
        &mut self,
        repo: &RepoInfo,
        data: Vec<u8>,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(PostUploadPackRequest {
            repository: Some(self.build_repo(repo)),
            data,
            ..Default::default()
        });
        self.apply_auth(&mut req);
        let mut stream = self.smart_http.post_upload_pack(req).await?.into_inner();

        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            let mut total = 0usize;
            loop {
                match stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        total += chunk.data.len();
                        if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            tracing::warn!(
                                "upload-pack: client disconnected after {} bytes",
                                total
                            );
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::error!("upload-pack response: {}", e);
                        let _ = tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
            tracing::info!("post_upload_pack stream response: {} bytes", total);
        });
        Ok(ReceiverStream::new(rx))
    }

    pub async fn post_upload_pack_with_sidechannel(
        &mut self,
        repo: &RepoInfo,
        request_body: Vec<u8>,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        // First, establish yamux session for sidechannel data transfer
        tracing::info!("yamux: connecting to Gitaly at {}", self.server.address);
        let session = sidechannel::YamuxSession::connect(&self.server.address).await
            .map_err(|e| tonic::Status::internal(format!("yamux connect: {}", e)))?;
        tracing::info!("yamux: connected");

        tracing::info!("yamux: registering sidechannel");
        let (key_hex, rx) = session.register_sidechannel().await
            .map_err(|e| tonic::Status::internal(format!("sidechannel register: {}", e)))?;
        tracing::info!("yamux: sidechannel registered, key={}", key_hex);

        // Create a gRPC channel that uses the yamux stream as transport
        let yamux_channel = session.create_grpc_channel()
            .await
            .map_err(|e| tonic::Status::internal(format!("create grpc channel: {}", e)))?;
        
        // Create a new SmartHttpServiceClient that uses the yamux channel
        let mut yamux_smart_http = SmartHttpServiceClient::new(yamux_channel);
        
        // Prepare gRPC request
        let mut req = tonic::Request::new(PostUploadPackWithSidechannelRequest {
            repository: Some(self.build_repo(repo)),
        });
        self.apply_auth(&mut req);
        req.metadata_mut().insert(
            "gitaly-sidechannel-id",
            key_hex.parse().unwrap(),
        );

        // Spawn gRPC call in a separate task so it doesn't block sidechannel handling
        let grpc_handle = tokio::spawn(async move {
            tracing::info!("yamux: calling gRPC PostUploadPackWithSidechannel");
            yamux_smart_http.post_upload_pack_with_sidechannel(req).await
        });

        // Wait for sidechannel stream to be ready
        tracing::info!("yamux: waiting for sidechannel stream");
        let mut sidechannel = rx.await
            .map_err(|_| tonic::Status::internal("sidechannel stream not received"))?;

        // Write request body to sidechannel using pktline framing
        // Gitaly's ServerConn.Read() strips pktline framing before passing to git-upload-pack
        tracing::info!("yamux: writing {} bytes to sidechannel (pktline framed)", request_body.len());
        sidechannel.write_pktline_framed(&request_body).await
            .map_err(|e| tonic::Status::internal(format!("sidechannel write: {}", e)))?;
        tracing::info!("yamux: request body written, flushing");
        
        // Flush to ensure data is sent
        sidechannel.flush().await
            .map_err(|e| tonic::Status::internal(format!("sidechannel flush: {}", e)))?;

        // Close write side to signal EOF to Gitaly
        // ClientConn.CloseWrite() sends a flush packet "0000"
        sidechannel.close_write().await
            .map_err(|e| tonic::Status::internal(format!("sidechannel close_write: {}", e)))?;

        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            let _session = session;
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0usize;
            loop {
                match sidechannel.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        total += n;
                        if tx.send(Ok(Bytes::copy_from_slice(&buf[..n]))).await.is_err() {
                            tracing::warn!("yamux: client disconnected after {} bytes", total);
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::error!("yamux: sidechannel read error: {}", e);
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
            tracing::info!("yamux: received {} bytes from sidechannel", total);
            match grpc_handle.await {
                Ok(Ok(_)) => tracing::info!("yamux: gRPC call completed, pack_data={} bytes", total),
                Ok(Err(e)) => tracing::error!("yamux: gRPC call failed: {}", e),
                Err(e) => tracing::error!("yamux: gRPC task failed: {}", e),
            }
        });

        Ok(ReceiverStream::new(rx))
    }

    pub async fn post_receive_pack(
        &mut self,
        repo: &RepoInfo,
        data: impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static,
        gl_id: &str,
        gl_username: &str,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let repo = self.build_repo(repo);
        tracing::info!(
            "post_receive_pack: repo={:?}, gl_id={}, gl_username={}",
            repo,
            gl_id,
            gl_username,
        );
        let header = PostReceivePackRequest {
            repository: Some(repo.clone()),
            data: vec![],
            gl_id: gl_id.to_string(),
            gl_repository: repo.gl_repository.clone(),
            gl_username: gl_username.to_string(),
            ..Default::default()
        };

        let (tx, rx) = mpsc::channel::<PostReceivePackRequest>(16);
        tx.send(header)
            .await
            .map_err(|_| tonic::Status::internal("receive-pack header dropped"))?;
        tokio::spawn(async move {
            tokio::pin!(data);
            while let Some(item) = data.next().await {
                match item {
                    Ok(bytes) if bytes.is_empty() => {}
                    Ok(bytes) => {
                        let msg = PostReceivePackRequest {
                            data: bytes.to_vec(),
                            ..Default::default()
                        };
                        if tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::error!("receive-pack request stream: {}", e);
                        break;
                    }
                }
            }
        });

        let mut req = tonic::Request::new(ReceiverStream::new(rx));
        self.apply_auth(&mut req);

        let mut response_stream = self.smart_http.post_receive_pack(req).await?.into_inner();
        let (out_tx, out_rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            let mut total = 0usize;
            loop {
                match response_stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        total += chunk.data.len();
                        if out_tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            tracing::warn!(
                                "receive-pack: client disconnected after {} bytes",
                                total
                            );
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::error!("receive-pack response: {}", e);
                        let _ = out_tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
            tracing::info!("post_receive_pack response: {} bytes", total);
        });
        Ok(ReceiverStream::new(out_rx))
    }

    /// Stream an archive for an already-built `GetArchiveRequest` (as handed to us
    /// by Rails in the `git-archive:` send-data payload).
    pub async fn get_archive(
        &mut self,
        request: GetArchiveRequest,
    ) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(request);
        self.apply_auth(&mut req);
        let mut stream = self.repository.get_archive(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    /// Stream archive bytes without buffering the whole payload in Workhorse.
    pub async fn stream_archive(
        &mut self,
        repo: &RepoInfo,
        commit_id: &str,
        prefix: &str,
        format: i32,
        path: &[u8],
        include_lfs_blobs: bool,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(GetArchiveRequest {
            repository: Some(self.build_repo(repo)),
            commit_id: commit_id.to_string(),
            prefix: prefix.to_string(),
            format,
            path: path.to_vec(),
            exclude: Vec::new(),
            elide_path: false,
            include_lfs_blobs,
        });
        self.apply_auth(&mut req);
        let mut response_stream = self.repository.get_archive(req).await?.into_inner();
        let (out_tx, out_rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            loop {
                match response_stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        if out_tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = out_tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
        });
        Ok(ReceiverStream::new(out_rx))
    }

    pub async fn get_snapshot(
        &mut self,
        repo: &RepoInfo,
        commit_id: &str,
    ) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(GetSnapshotRequest {
            repository: Some(self.build_repo(repo)),
            commit_id: commit_id.to_string(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.repository.get_snapshot(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    /// Stream a snapshot tarball instead of buffering it in Workhorse.
    pub async fn get_snapshot_stream(
        &mut self,
        repo: &RepoInfo,
        commit_id: &str,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(GetSnapshotRequest {
            repository: Some(self.build_repo(repo)),
            commit_id: commit_id.to_string(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.repository.get_snapshot(req).await?.into_inner();
        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            loop {
                match stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
        });
        Ok(ReceiverStream::new(rx))
    }

    pub async fn get_blob(
        &mut self,
        repo: &RepoInfo,
        oid: &str,
        limit: i64,
    ) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(GetBlobRequest {
            repository: Some(self.build_repo(repo)),
            oid: oid.to_string(),
            limit,
        });
        self.apply_auth(&mut req);
        let mut stream = self.blob.get_blob(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    /// Stream a blob, returning metadata from the first message so the caller
    /// can set `Content-Length`/`Content-Type` before forwarding the body.
    pub async fn get_blob_stream(
        &mut self,
        repo: &RepoInfo,
        oid: &str,
        limit: i64,
    ) -> Result<(BlobStreamHead, ReceiverStream<Result<Bytes, io::Error>>), tonic::Status> {
        let mut req = tonic::Request::new(GetBlobRequest {
            repository: Some(self.build_repo(repo)),
            oid: oid.to_string(),
            limit,
        });
        self.apply_auth(&mut req);
        let mut stream = self.blob.get_blob(req).await?.into_inner();

        let first = stream.message().await?;
        let (head, first_data) = match first {
            Some(chunk) => (
                BlobStreamHead {
                    size: chunk.size,
                    oid: chunk.oid,
                    is_binary: chunk.is_binary,
                    first_data: chunk.data.clone(),
                },
                chunk.data,
            ),
            None => (
                BlobStreamHead {
                    size: 0,
                    oid: String::new(),
                    is_binary: false,
                    first_data: Vec::new(),
                },
                Vec::new(),
            ),
        };

        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            if !first_data.is_empty() && tx.send(Ok(Bytes::from(first_data))).await.is_err() {
                return;
            }
            loop {
                match stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
        });
        Ok((head, ReceiverStream::new(rx)))
    }

    pub async fn get_blob_with_meta(
        &mut self,
        repo: &RepoInfo,
        oid: &str,
        limit: i64,
    ) -> Result<BlobMeta, tonic::Status> {
        let mut req = tonic::Request::new(GetBlobRequest {
            repository: Some(self.build_repo(repo)),
            oid: oid.to_string(),
            limit,
        });
        self.apply_auth(&mut req);
        let mut stream = self.blob.get_blob(req).await?.into_inner();
        let mut meta = BlobMeta {
            oid: String::new(),
            size: 0,
            data: Vec::new(),
        };
        while let Some(chunk) = stream.message().await? {
            if meta.size == 0 && chunk.size != 0 {
                meta.size = chunk.size;
            }
            if meta.oid.is_empty() && !chunk.oid.is_empty() {
                meta.oid = chunk.oid;
            }
            meta.data.extend_from_slice(&chunk.data);
        }
        if meta.size == 0 {
            meta.size = meta.data.len() as i64;
        }
        Ok(meta)
    }

    pub async fn tree_entry(
        &mut self,
        repo: &RepoInfo,
        revision: &str,
        path: &str,
        max_size: i64,
    ) -> Result<TreeEntryBlob, tonic::Status> {
        let mut req = tonic::Request::new(TreeEntryRequest {
            repository: Some(self.build_repo(repo)),
            revision: revision.as_bytes().to_vec(),
            path: path.as_bytes().to_vec(),
            limit: 0,
            max_size,
        });
        self.apply_auth(&mut req);
        let mut stream = self.commit.tree_entry(req).await?.into_inner();
        let mut entry = TreeEntryBlob {
            object_type: 0,
            oid: String::new(),
            size: 0,
            mode: 0,
            data: Vec::new(),
        };
        while let Some(chunk) = stream.message().await? {
            if !chunk.oid.is_empty() {
                entry.oid = chunk.oid;
            }
            if chunk.size != 0 {
                entry.size = chunk.size;
            }
            if chunk.mode != 0 {
                entry.mode = chunk.mode;
            }
            let ty = chunk.r#type as i32;
            if ty != 0 {
                entry.object_type = ty;
            }
            entry.data.extend_from_slice(&chunk.data);
        }
        Ok(entry)
    }

    pub async fn find_commit_id(
        &mut self,
        repo: &RepoInfo,
        revision: &str,
    ) -> Result<Option<String>, tonic::Status> {
        let mut req = tonic::Request::new(FindCommitRequest {
            repository: Some(self.build_repo(repo)),
            revision: revision.as_bytes().to_vec(),
            trailers: false,
        });
        self.apply_auth(&mut req);
        let resp = self.commit.find_commit(req).await?.into_inner();
        Ok(resp.commit.map(|c| c.id).filter(|s| !s.is_empty()))
    }

    pub async fn last_commit_id_for_path(
        &mut self,
        repo: &RepoInfo,
        revision: &str,
        path: &str,
    ) -> Result<Option<String>, tonic::Status> {
        let mut req = tonic::Request::new(LastCommitForPathRequest {
            repository: Some(self.build_repo(repo)),
            revision: revision.as_bytes().to_vec(),
            path: path.as_bytes().to_vec(),
            literal_pathspec: true,
        });
        self.apply_auth(&mut req);
        let resp = self.commit.last_commit_for_path(req).await?.into_inner();
        Ok(resp.commit.map(|c| c.id).filter(|s| !s.is_empty()))
    }

    pub async fn get_tree_entries(
        &mut self,
        repo: &RepoInfo,
        revision: &str,
        path: &str,
        recursive: bool,
    ) -> Result<Vec<gitaly::TreeEntry>, tonic::Status> {
        let mut req = tonic::Request::new(GetTreeEntriesRequest {
            repository: Some(self.build_repo(repo)),
            revision: revision.as_bytes().to_vec(),
            path: path.as_bytes().to_vec(),
            recursive,
            // Rails lib/gitlab/gitaly_client/commit_service.rb uses TREES_FIRST.
            sort: 1,
            pagination_params: None,
            skip_flat_paths: true,
            with_last_commit: false,
        });
        self.apply_auth(&mut req);
        let mut stream = self.commit.get_tree_entries(req).await?.into_inner();
        let mut entries = Vec::new();
        while let Some(chunk) = stream.message().await? {
            entries.extend(chunk.entries);
        }
        Ok(entries)
    }

    pub async fn find_commits(
        &mut self,
        repo: &RepoInfo,
        revision: &str,
        limit: i32,
        offset: i32,
        after: Option<prost_types::Timestamp>,
        before: Option<prost_types::Timestamp>,
    ) -> Result<Vec<GitCommit>, tonic::Status> {
        let mut req = tonic::Request::new(FindCommitsRequest {
            repository: Some(self.build_repo(repo)),
            revision: revision.as_bytes().to_vec(),
            limit,
            offset,
            paths: Vec::new(),
            follow: false,
            skip_merges: false,
            disable_walk: false,
            after,
            before,
            all: false,
            first_parent: false,
            author: Vec::new(),
            order: 0,
            trailers: false,
            include_shortstat: false,
            include_referenced_by: Vec::new(),
            message_regex: String::new(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.commit.find_commits(req).await?.into_inner();
        let mut commits = Vec::new();
        while let Some(chunk) = stream.message().await? {
            commits.extend(chunk.commits);
        }
        Ok(commits)
    }

    pub async fn find_commit_with_stats(
        &mut self,
        repo: &RepoInfo,
        revision: &str,
    ) -> Result<Option<GitCommit>, tonic::Status> {
        let mut req = tonic::Request::new(FindCommitsRequest {
            repository: Some(self.build_repo(repo)),
            revision: revision.as_bytes().to_vec(),
            limit: 1,
            offset: 0,
            paths: Vec::new(),
            follow: false,
            skip_merges: false,
            disable_walk: false,
            after: None,
            before: None,
            all: false,
            first_parent: false,
            author: Vec::new(),
            order: 0,
            trailers: true,
            include_shortstat: true,
            include_referenced_by: Vec::new(),
            message_regex: String::new(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.commit.find_commits(req).await?.into_inner();
        let mut commits = Vec::new();
        while let Some(chunk) = stream.message().await? {
            commits.extend(chunk.commits);
        }
        Ok(commits.into_iter().next())
    }

    pub async fn find_default_branch_name(
        &mut self,
        repo: &RepoInfo,
    ) -> Result<String, tonic::Status> {
        let mut req = tonic::Request::new(FindDefaultBranchNameRequest {
            repository: Some(self.build_repo(repo)),
            head_only: false,
        });
        self.apply_auth(&mut req);
        let resp = self.refs.find_default_branch_name(req).await?.into_inner();
        Ok(strip_branch_name(&resp.name))
    }

    pub async fn find_local_branches(
        &mut self,
        repo: &RepoInfo,
        sort_by: i32,
    ) -> Result<Vec<(String, GitCommit)>, tonic::Status> {
        let mut req = tonic::Request::new(FindLocalBranchesRequest {
            repository: Some(self.build_repo(repo)),
            sort_by,
            pagination_params: None,
            exclude_patterns: Vec::new(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.refs.find_local_branches(req).await?.into_inner();
        let mut branches = Vec::new();
        while let Some(chunk) = stream.message().await? {
            for branch in chunk.local_branches {
                let Some(commit) = branch.target_commit else {
                    continue;
                };
                branches.push((strip_branch_name(&branch.name), commit));
            }
        }
        Ok(branches)
    }

    pub async fn find_merged_branches(
        &mut self,
        repo: &RepoInfo,
        branch_names: &[String],
    ) -> Result<Vec<(String, String)>, tonic::Status> {
        let merged_branches = branch_names
            .iter()
            .map(|name| {
                if name.starts_with("refs/heads/") {
                    name.as_bytes().to_vec()
                } else {
                    format!("refs/heads/{name}").into_bytes()
                }
            })
            .collect();
        let mut req = tonic::Request::new(FindAllBranchesRequest {
            repository: Some(self.build_repo(repo)),
            merged_only: true,
            merged_branches,
        });
        self.apply_auth(&mut req);
        let mut stream = self.refs.find_all_branches(req).await?.into_inner();
        let mut out = Vec::new();
        while let Some(chunk) = stream.message().await? {
            for branch in chunk.branches {
                let target_id = branch.target.map(|c| c.id).unwrap_or_default();
                out.push((strip_branch_name(&branch.name), target_id));
            }
        }
        Ok(out)
    }

    pub async fn find_all_tags(
        &mut self,
        repo: &RepoInfo,
        key: i32,
        direction: i32,
    ) -> Result<Vec<gitaly::Tag>, tonic::Status> {
        use gitaly::find_all_tags_request::SortBy;
        let mut req = tonic::Request::new(FindAllTagsRequest {
            repository: Some(self.build_repo(repo)),
            sort_by: Some(SortBy {
                key,
                direction,
            }),
            pagination_params: None,
        });
        self.apply_auth(&mut req);
        let mut stream = self.refs.find_all_tags(req).await?.into_inner();
        let mut tags = Vec::new();
        while let Some(chunk) = stream.message().await? {
            tags.extend(chunk.tags);
        }
        Ok(tags)
    }

    pub async fn raw_diff(
        &mut self,
        repo: &RepoInfo,
        left_commit_id: &str,
        right_commit_id: &str,
    ) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(RawDiffRequest {
            repository: Some(self.build_repo(repo)),
            left_commit_id: left_commit_id.to_string(),
            right_commit_id: right_commit_id.to_string(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.diff.raw_diff(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    /// Stream a raw diff instead of buffering the whole payload.
    pub async fn raw_diff_stream(
        &mut self,
        repo: &RepoInfo,
        left_commit_id: &str,
        right_commit_id: &str,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(RawDiffRequest {
            repository: Some(self.build_repo(repo)),
            left_commit_id: left_commit_id.to_string(),
            right_commit_id: right_commit_id.to_string(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.diff.raw_diff(req).await?.into_inner();
        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            loop {
                match stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
        });
        Ok(ReceiverStream::new(rx))
    }

    pub async fn raw_patch(
        &mut self,
        repo: &RepoInfo,
        left_commit_id: &str,
        right_commit_id: &str,
    ) -> Result<Vec<u8>, tonic::Status> {
        let mut req = tonic::Request::new(RawPatchRequest {
            repository: Some(self.build_repo(repo)),
            left_commit_id: left_commit_id.to_string(),
            right_commit_id: right_commit_id.to_string(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.diff.raw_patch(req).await?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
        }
        Ok(data)
    }

    /// Stream a formatted patch instead of buffering the whole payload.
    pub async fn raw_patch_stream(
        &mut self,
        repo: &RepoInfo,
        left_commit_id: &str,
        right_commit_id: &str,
    ) -> Result<ReceiverStream<Result<Bytes, io::Error>>, tonic::Status> {
        let mut req = tonic::Request::new(RawPatchRequest {
            repository: Some(self.build_repo(repo)),
            left_commit_id: left_commit_id.to_string(),
            right_commit_id: right_commit_id.to_string(),
        });
        self.apply_auth(&mut req);
        let mut stream = self.diff.raw_patch(req).await?.into_inner();
        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
        tokio::spawn(async move {
            loop {
                match stream.message().await {
                    Ok(Some(chunk)) => {
                        if chunk.data.is_empty() {
                            continue;
                        }
                        if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx
                            .send(Err(io::Error::new(io::ErrorKind::Other, e)))
                            .await;
                        break;
                    }
                }
            }
        });
        Ok(ReceiverStream::new(rx))
    }
}

fn strip_branch_name(raw: &[u8]) -> String {
    let owned = String::from_utf8_lossy(raw);
    let name = owned.trim().trim_end_matches('\0');
    name.strip_prefix("refs/heads/")
        .unwrap_or(name)
        .to_string()
}

#[allow(dead_code)]
pub struct GitalyPool {
    clients: Arc<Mutex<HashMap<String, Arc<Mutex<GitalyClient>>>>>,
    server: GitalyServer,
}

#[allow(dead_code)]
impl GitalyPool {
    pub fn new(server: GitalyServer) -> Self {
        Self {
            clients: Arc::new(Mutex::new(HashMap::new())),
            server,
        }
    }

    pub async fn get(&self) -> io::Result<Arc<Mutex<GitalyClient>>> {
        let key = self.server.address.clone();
        let mut map = self.clients.lock().await;
        if let Some(client) = map.get(&key) {
            return Ok(client.clone());
        }
        let client = GitalyClient::connect(&self.server).await?;
        let client = Arc::new(Mutex::new(client));
        map.insert(key, client.clone());
        Ok(client)
    }

    pub async fn remove(&self) {
        let key = self.server.address.clone();
        self.clients.lock().await.remove(&key);
    }
}

#[allow(dead_code)]
pub fn parse_gitaly_address(address: &str) -> Option<(String, u16)> {
    if address.starts_with("unix:") {
        return Some((address.to_string(), 0));
    }
    let parts: Vec<&str> = address.rsplitn(2, ':').collect();
    if parts.len() == 2 {
        let host = parts[1].to_string();
        if let Ok(port) = parts[0].parse::<u16>() {
            return Some((host, port));
        }
    }
    Some((address.to_string(), 8075))
}

#[allow(dead_code)]
pub fn resolve_repo_path(gitaly_repo: &Repository) -> Result<PathBuf, std::io::Error> {
    let relative = &gitaly_repo.relative_path;
    let default_path = format!("/var/opt/gitlab/git-data/repositories/{}", relative);
    let repo_path = PathBuf::from(&default_path);
    if repo_path.exists() {
        return Ok(repo_path);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("repository not found: {}", default_path),
    ))
}

/// Map Gitaly archive RPC failures to HTTP, matching Go workhorse
/// (`ResourceExhausted` -> 429).
pub fn archive_http_status(code: tonic::Code) -> axum::http::StatusCode {
    match code {
        tonic::Code::ResourceExhausted => axum::http::StatusCode::TOO_MANY_REQUESTS,
        tonic::Code::NotFound => axum::http::StatusCode::NOT_FOUND,
        tonic::Code::InvalidArgument => axum::http::StatusCode::BAD_REQUEST,
        tonic::Code::PermissionDenied => axum::http::StatusCode::FORBIDDEN,
        _ => axum::http::StatusCode::BAD_GATEWAY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_gitaly_address() {
        let (host, port) = parse_gitaly_address("localhost:8075").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, 8075);
    }

    #[test]
    fn test_parse_gitaly_address_unix() {
        let (path, port) = parse_gitaly_address("unix:/var/opt/gitlab/gitaly/gitaly.socket").unwrap();
        assert_eq!(path, "unix:/var/opt/gitlab/gitaly/gitaly.socket");
        assert_eq!(port, 0);
    }

    #[test]
    fn test_parse_gitaly_address_default_port() {
        let (host, port) = parse_gitaly_address("gitaly.internal").unwrap();
        assert_eq!(host, "gitaly.internal");
        assert_eq!(port, 8075);
    }

    #[test]
    fn test_apply_gitaly_auth_skips_empty_token() {
        let mut req = tonic::Request::new(());
        apply_gitaly_auth(&mut req, "");
        assert!(req.metadata().get("authorization").is_none());
    }

    #[test]
    fn test_apply_gitaly_auth_sets_bearer() {
        let mut req = tonic::Request::new(());
        apply_gitaly_auth(&mut req, "secret");
        assert_eq!(
            req.metadata().get("authorization").unwrap().to_str().unwrap(),
            "Bearer secret"
        );
    }

    #[test]
    fn archive_http_status_maps_resource_exhausted_to_429() {
        assert_eq!(
            archive_http_status(tonic::Code::ResourceExhausted),
            axum::http::StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            archive_http_status(tonic::Code::NotFound),
            axum::http::StatusCode::NOT_FOUND
        );
        assert_eq!(
            archive_http_status(tonic::Code::Internal),
            axum::http::StatusCode::BAD_GATEWAY
        );
    }
}
