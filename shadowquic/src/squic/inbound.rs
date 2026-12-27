use bytes::Bytes;
use std::{collections::HashMap, pin::Pin, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    select,
    sync::{
        Mutex,
        mpsc::{Sender, channel},
    },
};
use tracing::{Instrument, debug, info, info_span, trace};

use crate::{
    AnyUdpRecv, AnyUdpSend, ProxyRequest, StatsContext, Stoppable, TcpSession, TcpTrait,
    UdpSession, UserContext,
    config::{AuthUser, FecCfg},
    error::{SError, SResult},
    msgs::{
        SEncode,
        socks5::SocksAddr,
        squic::{
            ExtOpcodeConn, ExtOpcodeFec, ExtOpcodeUser, FEC_PARAMETER_VERSION, FECParameter,
            SQ_REQ_AUTHENTICATE, SQExtError, SQExtOpcode, SQReq, SunnyCredential, UserStats,
        },
    },
    quic::SQConnTrait,
    squic::wait_sunny_auth,
    utils::{dual_socket::ToCanonical, log::fetch_add_req_cnt},
};

use super::{SQConn, handle_udp_packet_recv, handle_udp_recv_ctrl, handle_udp_send};

pub type SunnyQuicUsers = Arc<HashMap<SunnyCredential, String>>;

#[async_trait::async_trait]
pub trait UserManager: Send + Sync {
    async fn add_user(&self, user: AuthUser) -> Result<(), SQExtError>;
    async fn remove_user(&self, username: &str) -> Result<(), SQExtError>;
    async fn list_users(&self) -> Result<Vec<String>, SQExtError>;
    async fn get_user_stats(&self, username: &str) -> Result<UserStats, SQExtError>;
    async fn get_all_stats(&self) -> Result<Vec<UserStats>, SQExtError>;
    async fn kill_user_conns(&self, username: &str) -> Result<(), SQExtError>;
    async fn clear_user_stats(&self, username: &str) -> Result<(), SQExtError>;
    async fn clear_all_stats(&self) -> Result<(), SQExtError>;
}

struct TraceCtx {
    req_id: u32,
    inbound_span: tracing::Span,
}

tokio::task_local! {
    static TRACE_CTX: TraceCtx;
}

#[derive(Clone)]
pub struct SQServerConn<C: SQConnTrait> {
    pub inner: SQConn<C>,
    pub users: SunnyQuicUsers,
    pub user_manager: Option<Arc<dyn UserManager>>,
    pub fec_cfg: Option<FecCfg>,
    pub fec_negotiated: Arc<Mutex<Option<FECParameter>>>,
}
impl<C: SQConnTrait> SQServerConn<C> {
    pub async fn handle_connection(
        self: Arc<Self>,
        req_send: Sender<ProxyRequest>,
    ) -> Result<(), SError> {
        let conn_clone = self.inner.clone();
        let fut1 = async move { handle_udp_packet_recv(conn_clone).await };

        let fut2 = async move {
            let conn = &self.inner;
            while conn.close_reason().is_none() {
                select! {
                    bi = conn.accept_bi() => {
                        let (send, recv, id) = bi?;
                        let req_id = fetch_add_req_cnt();
                        let span = info_span!("bistream", id = id, req_id);
                        trace!(event = "squic:bidirectional_stream_accepted", "bistream accepted");
                        let self_clone = self.clone();
                        tokio::spawn(
                                TRACE_CTX.scope(TraceCtx { req_id, inbound_span: tracing::Span::current() }, self_clone.handle_bistream(send, recv, req_send.clone()))
                                .instrument(span),
                        );
                    },
                }
            }
            Ok(())
        };
        tokio::try_join!(fut1, fut2)?;
        Ok(())
    }
    async fn handle_bistream(
        self: Arc<Self>,
        send: C::SendStream,
        mut recv: C::RecvStream,
        req_send: Sender<ProxyRequest>,
    ) -> Result<(), SError> {
        // We can direct decode the whole SQReq.
        // Attackers may create malicious extention with long vector
        // to exhaust server memory
        let cmd = SQReq::decode_tag(&mut recv).await?;
        let mut user = None;
        if cmd != SQ_REQ_AUTHENTICATE {
            user = Some(wait_sunny_auth(&self.inner).await?);
        }

        let req = SQReq::decode_with_tag(cmd, &mut recv).await?;
        let (req_id, inbound_span) = TRACE_CTX
            .try_with(|ctx| (ctx.req_id, ctx.inbound_span.clone()))
            .unwrap_or((fetch_add_req_cnt(), tracing::Span::current()));
        // let rate: f32 = (self.0.conn.stats().path.lost_packets as f32)
        //     / ((self.0.conn.stats().path.sent_packets + 1) as f32);
        // info!(
        //     "packet_loss_rate:{:.2}%, rtt:{:?}, mtu:{}",
        //     rate * 100.0,
        //     self.0.conn.rtt(),
        //     self.0.conn.stats().path.current_mtu,
        // );
        match req {
            SQReq::SQConnect(dst) => {
                let user = user.unwrap();
                info!(event = "squic:tcp_request_accepted", dst = %dst, "tcp connect request accepted");
                let tcp: TcpSession = TcpSession {
                    stream: Box::new(Unsplit { s: send, r: recv }),
                    dst,
                    src_addr: Some(self.inner.conn.remote_address().to_canonical()),
                    user_context: UserContext {
                        inbound_tag: String::new(),
                        preferred_outbound: None,
                        dns_query: Vec::new(),
                        stats: Some(StatsContext {
                            username: user,
                            conn_handle: Arc::downgrade(&(self.clone() as Arc<dyn Stoppable>)),
                            conn_id: self.inner.conn.peer_id(),
                        }),
                        req_id,
                        ..Default::default()
                    },
                };
                req_send
                    .send(ProxyRequest::Tcp(tcp))
                    .await
                    .map_err(|_| SError::OutboundUnavailable)?;
            }
            ref req @ (SQReq::SQAssociatOverDatagram(ref dst)
            | SQReq::SQAssociatOverStream(ref dst)) => {
                let user = user.unwrap();
                info!(event = "squic:udp_associate_request_accepted", bind_addr = %dst, "udp associate request accepted");
                let (local_send, udp_recv) = channel::<(Bytes, SocksAddr)>(32);
                let (udp_send, local_recv) = channel::<(Bytes, SocksAddr)>(32);
                let publish_request = async {
                    let udp = UdpSession::<AnyUdpRecv, AnyUdpSend> {
                        recv: Box::new(udp_recv),
                        send: Arc::new(udp_send),
                        stream: None,
                        bind_addr: dst.clone(),
                        dst: dst.clone(),
                        src_addr: Some(self.inner.conn.remote_address().to_canonical()),
                        user_context: UserContext {
                            inbound_tag: String::new(),
                            preferred_outbound: None,
                            dns_query: Vec::new(),
                            stats: Some(StatsContext {
                                username: user,
                                conn_handle: Arc::downgrade(&(self.clone() as Arc<dyn Stoppable>)),
                                conn_id: self.inner.conn.peer_id(),
                            }),
                            req_id,
                            ..Default::default()
                        },
                    }
                    .wait_first_packet()
                    .await?;
                    tracing::trace!(event = "squic:udp_request_accepted", dst = %udp.dst,"udp request accepted");
                    req_send
                        .send(ProxyRequest::Udp(udp))
                        .await
                        .map_err(|_| SError::OutboundUnavailable)
                };
                let local_send = Arc::new(local_send);
                let fut1 = handle_udp_send(
                    send,
                    Box::new(local_recv),
                    self.inner.clone(),
                    req == &SQReq::SQAssociatOverStream(dst.clone()),
                );
                let fut2 = handle_udp_recv_ctrl(recv, local_send, self.inner.clone());
                tokio::try_join!(fut1, fut2, publish_request)?;
            }
            SQReq::SQAuthenticate(passwd_hash) => {
                if let Some(name) = self.users.get(passwd_hash.as_ref()) {
                    inbound_span.record("user", name.as_str());
                    tracing::debug!(
                        event = "squic:authentication_succeeded",
                        "sunnyquic authentication succeeded"
                    );
                    self.inner
                        .authed
                        .set(Ok(name.clone()))
                        .expect("repeated authentication!");
                } else {
                    tracing::error!(
                        event = "squic:authentication_failed",
                        "authentication failed"
                    );
                    // 263 is tested result by connecting with sunnyquic client to
                    // cloudflare.com:443
                    self.inner.close(263, &[]);
                    return Err(SError::SunnyAuthError("Wrong password/username".into()));
                }
            }
            SQReq::SQExtension(ext_opcode) => {
                self.handle_extension(ext_opcode, send, recv).await?;
            }
            SQReq::SQBind(_) => {
                tracing::error!(
                    event = "squic:unsupported_command",
                    "bind cmd is not implemented"
                );
                return Err(SError::ProtocolUnimpl);
            }
        }
        Ok(())
    }
    pub(crate) async fn handle_extension(
        &self,
        ext_opcode: SQExtOpcode,
        mut send: C::SendStream,
        mut _recv: C::RecvStream,
    ) -> SResult<()> {
        match ext_opcode {
            SQExtOpcode::Conn(conn_opcode) => match conn_opcode {
                ExtOpcodeConn::GetConnStats => {
                    let stats = self.inner.get_conn_stats().ok_or(SQExtError::NotAvailable);
                    stats.encode(&mut send).await?;
                }
            },
            SQExtOpcode::User(user_opcode) => {
                self.handle_user_extension(user_opcode, &mut send).await?;
            }
            SQExtOpcode::Fec(fec_opcode) => {
                self.handle_fec_extension(fec_opcode, &mut send).await?;
            }
        }
        Ok(())
    }

    async fn handle_fec_extension(
        &self,
        fec_opcode: ExtOpcodeFec,
        send: &mut C::SendStream,
    ) -> SResult<()> {
        match fec_opcode {
            ExtOpcodeFec::GetFECStats => {
                let stats = self.inner.get_fec_stats().ok_or(SQExtError::NotAvailable);
                stats.encode(send).await?;
            }
            ExtOpcodeFec::Advertise(req) => {
                if !self.inner.conn.supports_fec() {
                    Err::<FECParameter, SQExtError>(SQExtError::NotAvailable)
                        .encode(send)
                        .await?;
                    return Ok(());
                }
                if let Err(reason) = req.validate() {
                    Err::<FECParameter, SQExtError>(SQExtError::Other(reason.to_owned()))
                        .encode(send)
                        .await?;
                    return Ok(());
                }
                self.inner.conn.wait_fec_ready().await?;

                let mut negotiated = self.fec_negotiated.lock().await;
                if negotiated.is_some() {
                    Err::<FECParameter, SQExtError>(SQExtError::Other(
                        "FEC parameters cannot be changed during a connection".into(),
                    ))
                    .encode(send)
                    .await?;
                    return Ok(());
                }

                let server_rx = self.fec_cfg.as_ref().and_then(|f| f.rx);
                let server_tx = self.fec_cfg.as_ref().and_then(|f| f.tx);

                // `req.tx_*` is client->server (server RX).
                let ((tx_n, tx_k, tx_flush_timeout), arm_rx) = match server_rx {
                    None => ((0, 0, 0), false),
                    Some(srx) if !srx.is_enabled() => ((0, 0, 0), false),
                    Some(srx) if srx.is_initial() => {
                        let (srx_n, srx_k) = srx.resolved_dimensions().unwrap();
                        let srx_ft = srx.effective_flush_timeout_ms_u32();
                        if req.tx_n == 0 {
                            ((0, 0, 0), false)
                        } else {
                            ((srx_n, srx_k, srx_ft), false)
                        }
                    }
                    Some(srx) => {
                        if req.tx_n == 0 {
                            ((0, 0, 0), false)
                        } else {
                            let (n, k) = srx.fixed_dimensions().unwrap_or((req.tx_n, req.tx_k));
                            let ft = srx
                                .flush_timeout
                                .map_or(req.tx_flush_timeout, |d| (*d).min(u32::MAX as u64) as u32);
                            ((n, k, ft), true)
                        }
                    }
                };

                // `req.rx_*` is server->client (server TX).
                let ((rx_n, rx_k, rx_flush_timeout), enable_tx) = match server_tx {
                    None => ((0, 0, 0), false),
                    Some(stx) if !stx.is_enabled() => ((0, 0, 0), false),
                    Some(stx) if stx.is_initial() => {
                        let (stx_n, stx_k) = stx.resolved_dimensions().unwrap();
                        let stx_ft = stx.effective_flush_timeout_ms_u32();
                        if (req.rx_n, req.rx_k) != (stx_n, stx_k) {
                            Err::<FECParameter, SQExtError>(SQExtError::Other(
                                "FEC parameters conflict with server initial TX FEC".into(),
                            ))
                            .encode(send)
                            .await?;
                            return Ok(());
                        }
                        ((stx_n, stx_k, stx_ft), false)
                    }
                    Some(stx) => {
                        if req.rx_n == 0 {
                            ((0, 0, 0), false)
                        } else {
                            let ft = stx
                                .flush_timeout
                                .map_or(req.rx_flush_timeout, |d| (*d).min(u32::MAX as u64) as u32);
                            match stx.fixed_dimensions() {
                                None => ((req.rx_n, req.rx_k, ft), true),
                                Some((stx_n, stx_k)) if stx_n == req.rx_n && stx_k == req.rx_k => {
                                    ((stx_n, stx_k, ft), true)
                                }
                                Some(_) => ((0, 0, 0), false),
                            }
                        }
                    }
                };

                if arm_rx
                    && let Err(err) = self.inner.conn.arm_fec_receive(
                        tx_n,
                        tx_k,
                        Duration::from_millis(tx_flush_timeout as u64),
                    )
                {
                    Err::<FECParameter, SQExtError>(err).encode(send).await?;
                    return Ok(());
                }

                let tx_adaptive = u8::from(
                    tx_n > 0 && req.tx_adaptive != 0 && server_rx.is_some_and(|rx| rx.adaptive),
                );
                let rx_adaptive = u8::from(
                    rx_n > 0 && req.rx_adaptive != 0 && server_tx.is_some_and(|tx| tx.adaptive),
                );
                if enable_tx {
                    let flush_timeout = Duration::from_millis(rx_flush_timeout.into());
                    if let Err(err) =
                        self.inner
                            .conn
                            .enable_fec_transmit(rx_n, rx_k, flush_timeout, None)
                    {
                        Err::<FECParameter, SQExtError>(err).encode(send).await?;
                        return Ok(());
                    }
                    if rx_adaptive != 0 {
                        self.inner.start_adaptive_fec(rx_n, rx_k, flush_timeout);
                    }
                }

                let resp = FECParameter {
                    version: FEC_PARAMETER_VERSION,
                    tx_n,
                    tx_k,
                    tx_adaptive,
                    tx_flush_timeout,
                    rx_n,
                    rx_k,
                    rx_adaptive,
                    rx_flush_timeout,
                };
                *negotiated = Some(resp);
                if resp.has_any_enabled() {
                    info!(
                        event = "fec:negotiated",
                        client_tx_n = resp.tx_n,
                        client_tx_k = resp.tx_k,
                        client_tx_flush_ms = resp.tx_flush_timeout,
                        client_rx_n = resp.rx_n,
                        client_rx_k = resp.rx_k,
                        client_rx_flush_ms = resp.rx_flush_timeout,
                        "negotiated FEC parameters"
                    );
                } else {
                    debug!(
                        event = "fec:negotiation_rejected",
                        "rejected client FEC advertise"
                    );
                }
                Ok::<FECParameter, SQExtError>(resp).encode(send).await?;
            }
        }
        Ok(())
    }

    async fn handle_user_extension(
        &self,
        user_opcode: ExtOpcodeUser,
        send: &mut C::SendStream,
    ) -> SResult<()> {
        let authed_user = wait_sunny_auth(&self.inner).await?;
        if !authed_user.starts_with("admin") {
            (Err::<(), SQExtError>(SQExtError::PermissionDenied))
                .encode(send)
                .await?;
            return Ok(());
        }

        let user_manager = match self.user_manager.as_ref() {
            Some(user_manager) => user_manager,
            None => {
                (Err::<(), SQExtError>(SQExtError::NotAvailable))
                    .encode(send)
                    .await?;
                return Ok(());
            }
        };
        match user_opcode {
            ExtOpcodeUser::AddUser(user) => {
                info!(event = "user_api:user_add_requested", username = %user.username, "adding user");
                user_manager.add_user(user).await.encode(send).await?;
            }
            ExtOpcodeUser::RemoveUser(username) => {
                info!(event = "user_api:user_remove_requested", username = %username, "removing user");
                user_manager
                    .remove_user(&username)
                    .await
                    .encode(send)
                    .await?;
            }
            ExtOpcodeUser::ListUsers => {
                user_manager.list_users().await.encode(send).await?;
            }
            ExtOpcodeUser::GetUserStats(username) => {
                info!(event = "user_api:user_stats_requested", username = %username, "getting user stats");
                user_manager
                    .get_user_stats(&username)
                    .await
                    .encode(send)
                    .await?;
            }
            ExtOpcodeUser::GetAllStats => {
                info!(
                    event = "user_api:all_user_stats_requested",
                    "getting all user stats"
                );
                user_manager.get_all_stats().await.encode(send).await?;
            }
            ExtOpcodeUser::KillUserConn(username) => {
                info!(event = "user_api:user_connections_close_requested", username = %username, "killing user connections");
                user_manager
                    .kill_user_conns(&username)
                    .await
                    .encode(send)
                    .await?;
            }
            ExtOpcodeUser::ClearUserStats(username) => {
                info!(event = "user_api:user_stats_clear_requested", username = %username, "clearing user stats");
                user_manager
                    .clear_user_stats(&username)
                    .await
                    .encode(send)
                    .await?;
            }
            ExtOpcodeUser::ClearAllStats => {
                info!(
                    event = "user_api:all_user_stats_clear_requested",
                    "clearing all user stats"
                );
                user_manager.clear_all_stats().await.encode(send).await?;
            }
        }
        Ok(())
    }
}

impl<C: SQConnTrait> Stoppable for SQServerConn<C> {
    fn stop(&self) {
        self.inner.conn.close(0, &[]);
    }
}
#[derive(Debug)]
pub struct Unsplit<S, R> {
    pub s: S,
    pub r: R,
}
impl<S: AsyncWrite + Unpin + Sync + Send, R: AsyncRead + Unpin + Sync + Send> TcpTrait
    for Unsplit<S, R>
{
}

impl<S: AsyncWrite + Unpin, R: AsyncRead + Unpin> AsyncRead for Unsplit<S, R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.as_mut().r).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin, R: AsyncRead + Unpin> AsyncWrite for Unsplit<S, R> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        Pin::new(&mut self.as_mut().s).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.as_mut().s).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.as_mut().s).poll_shutdown(cx)
    }
}
