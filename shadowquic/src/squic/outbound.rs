use bytes::Bytes;
use std::ops::Deref;
use std::sync::Arc;

use std::time::{Duration, Instant};
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinSet;

use tokio::io::AsyncReadExt;
use tracing::Instrument;
use tracing::{error, info, trace, warn};

use crate::config::{AuthUser, FecCfg};
use crate::error::SResult;
use crate::msgs::squic::{
    ConnStats, ExtOpcodeConn, ExtOpcodeFec, ExtOpcodeUser, FECParameter, FECStats, SQExtError,
    SQExtOpcode, UserStats,
};
use crate::{
    ProxyRequest,
    error::SError,
    msgs::{SDecode, SEncode, socks5::SocksAddr, squic::SQReq},
    quic::{QuicConnection, SQConnTrait},
    squic::{handle_udp_recv_ctrl, handle_udp_send},
};

use super::{SQConn, SQConnStats, inbound::Unsplit};

#[derive(Clone)]
pub struct SQClientConn<C: SQConnTrait> {
    pub sq_conn: SQConn<C>,
    pub bg_task: Arc<JoinSet<SResult<()>>>,
}
impl<T: SQConnTrait> Deref for SQClientConn<T> {
    type Target = SQConn<T>;

    fn deref(&self) -> &Self::Target {
        &self.sq_conn
    }
}

/// Handling a proxy request and starting proxy task with given squic connection
#[hotpath::measure]
pub async fn handle_request<C: SQConnTrait>(
    req: ProxyRequest,
    conn: SQConn<C>,
    over_stream: bool,
    half_close_timeout: u64,
) -> Result<(), SError> {
    let (mut send, recv, _id) = QuicConnection::open_bi(&conn.conn).await?;
    let conn_clone = conn.clone();
    tokio::spawn(
        async move {
            let _ = print_stats(&conn_clone, false).await;
        }
        .in_current_span(),
    );
    match req {
        crate::ProxyRequest::Tcp(mut tcp_session) => {
            let fut = async move {
                info!(event = "squic:bidirectional_stream_opened", dst = %tcp_session.dst, "bistream opened for tcp");
                let req = SQReq::SQConnect(tcp_session.dst.clone());
                req.encode(&mut send).await?;
                trace!(event = "squic:tcp_request_sent", dst = %tcp_session.dst, "tcp connect req header sent");

                let u: (u64, u64) = crate::utils::copy::copy_bidirectional(
                    &mut Unsplit { s: send, r: recv },
                    &mut tcp_session.stream,
                    8 * 1024,
                    8 * 1024,
                    half_close_timeout,
                )
                .await?;

                info!(
                    upload = %format!("{} bytes", u.1),
                    download = %format!("{} bytes", u.0),
                    event = "squic:tcp_request_completed",
                    "request finished",

                );
                Ok(()) as Result<(), SError>
            };
            fut.await?;
        }

        crate::ProxyRequest::Udp(udp_session) => {
            let fut = async move {
                info!(event = "squic:bidirectional_stream_opened", bind_addr = %udp_session.bind_addr, "bistream opened for udp association");
                let req = if over_stream {
                    SQReq::SQAssociatOverStream(udp_session.bind_addr.clone())
                } else {
                    SQReq::SQAssociatOverDatagram(udp_session.bind_addr.clone())
                };

                req.encode(&mut send).await?;
                trace!(
                    event = "squic:udp_associate_request_sent",
                    "udp associate req header sent"
                );

                let fut2 = handle_udp_recv_ctrl(recv, udp_session.send.clone(), conn.clone());
                let fut1 = handle_udp_send(send, udp_session.recv, conn, over_stream);

                let fut3 = async {
                    if udp_session.stream.is_none() {
                        return Ok(());
                    }
                    let mut buf = [0u8];
                    udp_session
                        .stream
                        .unwrap()
                        .read_exact(&mut buf)
                        .await
                        .map_err(|x| SError::UDPSessionClosed(x.to_string()))?;
                    error!(
                        event = "squic:unexpected_control_data",
                        "unexpected data received from socks control stream"
                    );
                    Err(SError::UDPSessionClosed(
                        "unexpected data received from socks control stream".into(),
                    )) as Result<(), SError>
                };

                tokio::try_join!(fut1, fut2, fut3)?;
                info!(
                    event = "squic:udp_association_closed",
                    "udp association to {} ended",
                    udp_session.bind_addr.clone()
                );
                Ok(()) as Result<(), SError>
            };
            fut.await?;
        }
    }
    Ok(())
}

/// Helper function to create new stream for proxy dstination
#[allow(dead_code)]
pub async fn connect_tcp<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    dst: SocksAddr,
) -> Result<Unsplit<C::SendStream, C::RecvStream>, crate::error::SError> {
    let conn = sq_conn;

    let (mut send, recv, _id) = conn.open_bi().await?;

    info!(event = "squic:bidirectional_stream_opened", dst = %dst, "bistream opened for tcp");
    let req = SQReq::SQConnect(dst.clone());
    req.encode(&mut send).await?;
    trace!(
        event = "proxy:tcp_request_sent",
        "tcp connect req header sent"
    );

    Ok(Unsplit { s: send, r: recv })
}

pub async fn get_peer_conn_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
) -> SResult<Result<ConnStats, SQExtError>> {
    let (mut send, mut recv, _id) = sq_conn.open_bi().await?;
    let req = SQReq::SQExtension(SQExtOpcode::Conn(ExtOpcodeConn::GetConnStats));
    req.encode(&mut send).await?;
    let response = Result::<ConnStats, SQExtError>::decode(&mut recv).await?;
    Ok(response)
}

/// Query the peer's per-connection FEC counters from its perspective, without negotiating FEC.
/// A backend without FEC counters returns `SQExtError::NotAvailable`; an older peer
/// that doesn't recognize the opcode may close the stream without a response.
pub async fn get_peer_fec_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
) -> SResult<Result<FECStats, SQExtError>> {
    let (mut send, mut recv, _id) = sq_conn.open_bi().await?;
    let req = SQReq::SQExtension(SQExtOpcode::Fec(ExtOpcodeFec::GetFECStats));
    req.encode(&mut send).await?;
    let response = Result::<FECStats, SQExtError>::decode(&mut recv).await?;
    Ok(response)
}

/// Send a raw `FEC(0x3) -> Advertize(0x0)` extension request without modifying local FEC state.
pub async fn advertise_fec<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    param: FECParameter,
) -> SResult<Result<FECParameter, SQExtError>> {
    let (mut send, mut recv, _id) = sq_conn.open_bi().await?;
    let req = SQReq::SQExtension(SQExtOpcode::Fec(ExtOpcodeFec::Advertise(param)));
    req.encode(&mut send).await?;
    let response = Result::<FECParameter, SQExtError>::decode(&mut recv).await?;
    Ok(response)
}

/// Arm local RX FEC (if requested), advertise TX/RX parameters to the server,
/// and enable local TX FEC for any direction accepted by the server.
pub async fn negotiate_fec<C: SQConnTrait>(
    sq_conn: &SQConn<C>,
    param: FECParameter,
) -> SResult<Result<FECParameter, SQExtError>> {
    negotiate_fec_with_initial(sq_conn, param, false, false).await
}

async fn negotiate_fec_with_initial<C: SQConnTrait>(
    sq_conn: &SQConn<C>,
    param: FECParameter,
    tx_already_initial: bool,
    rx_already_initial: bool,
) -> SResult<Result<FECParameter, SQExtError>> {
    param
        .validate()
        .map_err(|e| SError::InvalidConfig(e.to_owned()))?;
    sq_conn.conn.wait_fec_ready().await?;
    if param.rx_n > 0 && !rx_already_initial {
        sq_conn
            .conn
            .arm_fec_receive(
                param.rx_n,
                param.rx_k,
                Duration::from_millis(param.rx_flush_timeout as u64),
            )
            .map_err(|e| SError::InvalidConfig(format!("failed to arm FEC receive: {e:?}")))?;
    }
    let resp = advertise_fec(sq_conn, param).await?;
    if let Ok(ack) = &resp {
        ack.validate().map_err(|_| SError::ProtocolViolation)?;
        if (ack.tx_n > 0 && ack.tx_adaptive != 0 && param.tx_adaptive == 0)
            || (ack.rx_n > 0 && ack.rx_adaptive != 0 && param.rx_adaptive == 0)
        {
            return Err(SError::ProtocolViolation);
        }
        if ack.rx_n > 0 && (ack.rx_n != param.rx_n || ack.rx_k != param.rx_k) {
            return Err(SError::ProtocolViolation);
        }
        if tx_already_initial {
            if ack.tx_n != param.tx_n || ack.tx_k != param.tx_k {
                return Err(SError::ProtocolViolation);
            }
        } else {
            if param.tx_n == 0 && ack.tx_n > 0 {
                return Err(SError::ProtocolViolation);
            }
            if ack.tx_n > 0 {
                let flush_timeout = Duration::from_millis(ack.tx_flush_timeout.into());
                sq_conn
                    .conn
                    .enable_fec_transmit(ack.tx_n, ack.tx_k, flush_timeout, None)
                    .map_err(|_| SError::ProtocolViolation)?;
                if ack.tx_adaptive != 0 {
                    sq_conn.start_adaptive_fec(ack.tx_n, ack.tx_k, flush_timeout);
                }
            }
        }
    }
    Ok(resp)
}

pub(crate) async fn apply_client_fec_negotiation<C: SQConnTrait>(
    sq_conn: &SQConn<C>,
    fec: &FecCfg,
) -> SResult<()> {
    let param = fec.to_client_fec_parameter();
    let tx_already_initial = fec.tx.is_some_and(|d| d.is_initial());
    let rx_already_initial = fec.rx.is_some_and(|d| d.is_initial());
    match negotiate_fec_with_initial(sq_conn, param, tx_already_initial, rx_already_initial).await {
        Ok(Ok(ack)) => {
            let tx_adaptive = ack.tx_adaptive != 0;
            let rx_adaptive = ack.rx_adaptive != 0;
            if ack.has_any_enabled() {
                info!(
                    event = "fec:negotiated",
                    tx_n = ack.tx_n,
                    tx_k = ack.tx_k,
                    tx_adaptive = tx_adaptive,
                    tx_flush_ms = ack.tx_flush_timeout,
                    rx_n = ack.rx_n,
                    rx_k = ack.rx_k,
                    rx_adaptive = rx_adaptive,
                    rx_flush_ms = ack.rx_flush_timeout,
                    "negotiated FEC parameters"
                );
            } else {
                info!(
                    event = "fec:negotiation_rejected",
                    "server rejected FEC for this connection"
                );
            }
            Ok(())
        }
        Ok(Err(ext_err)) => {
            warn!(
                event = "fec:negotiation_unavailable",
                error = ?ext_err,
                "server rejected FEC extension; continuing without negotiated FEC"
            );
            Ok(())
        }
        Err(SError::Io(err))
            if err.kind() == std::io::ErrorKind::UnexpectedEof
                && sq_conn.close_reason().is_none() =>
        {
            warn!(
                event = "fec:negotiation_unavailable",
                "peer does not support FEC subcommand; continuing without negotiated FEC"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub async fn add_user<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    username: &str,
    password: &str,
) -> SResult<Result<(), SQExtError>> {
    send_user_extension(
        sq_conn,
        ExtOpcodeUser::AddUser(AuthUser {
            username: username.to_owned(),
            password: password.to_owned(),
        }),
    )
    .await
}

pub async fn remove_user<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    username: &str,
) -> SResult<Result<(), SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::RemoveUser(username.to_owned())).await
}

pub async fn list_users<C: QuicConnection>(
    sq_conn: &SQConn<C>,
) -> SResult<Result<Vec<String>, SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::ListUsers).await
}

pub async fn get_user_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    username: &str,
) -> SResult<Result<UserStats, SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::GetUserStats(username.to_owned())).await
}

pub async fn get_all_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
) -> SResult<Result<Vec<UserStats>, SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::GetAllStats).await
}

pub async fn kill_user_conns<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    username: &str,
) -> SResult<Result<(), SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::KillUserConn(username.to_owned())).await
}

pub async fn clear_user_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    username: &str,
) -> SResult<Result<(), SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::ClearUserStats(username.to_owned())).await
}

pub async fn clear_all_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
) -> SResult<Result<(), SQExtError>> {
    send_user_extension(sq_conn, ExtOpcodeUser::ClearAllStats).await
}

async fn send_user_extension<C: QuicConnection, R: SDecode>(
    sq_conn: &SQConn<C>,
    opcode: ExtOpcodeUser,
) -> SResult<Result<R, SQExtError>> {
    let (mut send, mut recv, _id) = sq_conn.open_bi().await?;
    let req = SQReq::SQExtension(SQExtOpcode::User(opcode));
    req.encode(&mut send).await?;
    let response = Result::<R, SQExtError>::decode(&mut recv).await?;
    Ok(response)
}

/// `force` skips the 10s throttle, so a caller that needs the freshest sample
/// available (API probe) is not handed one taken before its own round trip. It
/// still yields to a refresh already in flight.
pub(crate) async fn print_stats<C: SQConnTrait>(sq_conn: &SQConn<C>, force: bool) -> SResult<()> {
    let Ok(_refresh) = sq_conn.stats_refresh.try_lock() else {
        return Ok(()); // if we can't get the lock, it means another task is already printing stats, so we skip this one.
    };
    if !force
        && sq_conn
            .stats
            .lock()
            .await
            .as_ref()
            .is_some_and(|stats| stats.time.elapsed() < Duration::from_secs(10))
    {
        return Ok(());
    }

    let uplink = sq_conn.get_conn_stats().ok_or(SError::ProtocolUnimpl)?;
    log_conn_stats(&uplink, "uplink");

    let refresh_conn_stats = async {
        let Ok(Ok(Ok(downlink))) =
            tokio::time::timeout(Duration::from_secs(10), get_peer_conn_stats(sq_conn)).await
        else {
            trace!(
                event = "recovery:peer_metrics_unavailable",
                "failed to get peer conn stats. Api may not be implemented"
            );
            return Err(SError::ProtocolUnimpl);
        };
        log_conn_stats(&downlink, "downlink");
        *sq_conn.stats.lock().await = Some(SQConnStats {
            uplink,
            downlink,
            fec_local: sq_conn.get_fec_stats(),
            fec_remote: None,
            time: Instant::now(),
            birth_time: sq_conn.birth_time,
        });
        Ok(())
    };

    if sq_conn.supports_fec() {
        // Publish the base sample without waiting for the optional FEC reply.
        let (_, fec_result) = tokio::try_join!(refresh_conn_stats, async {
            Ok(tokio::time::timeout(Duration::from_secs(1), get_peer_fec_stats(sq_conn)).await)
        })?;
        if let Ok(Ok(Ok(fec_remote))) = fec_result
            && let Some(stats) = sq_conn.stats.lock().await.as_mut()
        {
            if let Some(local_fec) = stats.fec_local.as_ref() {
                log_fec_stats(local_fec, &fec_remote);
            }
            stats.fec_remote = Some(fec_remote);
        }
        return Ok(());
    }

    refresh_conn_stats.await
}

fn log_conn_stats(stats: &ConnStats, direction: &'static str) {
    info!(event = "recovery:metrics_updated",
        packet_loss_rate=%format!("{:.2}%", stats.lost_packets as f32 / (stats.sent_packets + 1) as f32 * 100.0),
        rtt = %format!("{:.1}ms", stats.rtt),
        mtu = stats.current_mtu,
        "{} connection stats",
        direction
    );
}

fn log_fec_stats(local: &FECStats, remote: &FECStats) {
    if local.rx_source_symbols > 0 {
        info!(event = "recovery:metrics_updated",
            recovery_rate = %format!("{:.2}%", local.rx_recovered_symbols as f64 * 100.0 / (remote.tx_source_symbols as f64 + 1.0)),
            redundancy = %format!("{:.2}%", remote.tx_repair_symbols as f64 * 100.0 / (remote.tx_source_symbols as f64 + remote.tx_repair_symbols as f64 + 1.0)),
            "downlink FEC stats"
        );
    }
    if remote.rx_source_symbols > 0 {
        info!(event = "recovery:metrics_updated",
            recovery_rate = %format!("{:.2}%", remote.rx_recovered_symbols as f64 * 100.0 / (local.tx_source_symbols as f64 + 1.0)),
            redundancy = %format!("{:.2}%", local.tx_repair_symbols as f64 * 100.0 / (remote.tx_source_symbols as f64 + local.tx_repair_symbols as f64 + 1.0)),
            "uplink FEC stats"
        );
    }
}

/// associate a udp socket in the remote server
/// return a socket-like send, recv handle.
#[allow(dead_code)]
pub async fn associate_udp<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    dst: SocksAddr,
    over_stream: bool,
) -> Result<(Sender<(Bytes, SocksAddr)>, Receiver<(Bytes, SocksAddr)>), SError> {
    let conn = sq_conn;

    let (mut send, recv, _id) = conn.open_bi().await?;

    info!(event = "squic:bidirectional_stream_opened", bind_addr = %dst, "bistream opened for udp association");

    let req = if over_stream {
        SQReq::SQAssociatOverStream(dst.clone())
    } else {
        SQReq::SQAssociatOverDatagram(dst.clone())
    };
    req.encode(&mut send).await?;
    let (local_send, udp_recv) = channel::<(Bytes, SocksAddr)>(10);
    let (udp_send, local_recv) = channel::<(Bytes, SocksAddr)>(10);
    let local_send = Arc::new(local_send);
    let fut2 = handle_udp_recv_ctrl(recv, local_send, conn.clone());
    let fut1 = handle_udp_send(send, Box::new(local_recv), conn.clone(), over_stream);

    tokio::spawn(
        async {
            match tokio::try_join!(fut1, fut2) {
                Err(e) => error!(
                    event = "squic:udp_association_failed",
                    "udp association ended due to {}", e
                ),
                Ok(_) => trace!(
                    event = "squic:udp_association_closed",
                    "udp association ended"
                ),
            }
        }
        .in_current_span(),
    );

    Ok((udp_send, udp_recv))
}
