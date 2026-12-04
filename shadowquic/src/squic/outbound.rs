use bytes::Bytes;
use std::ops::Deref;
use std::sync::Arc;

use std::time::{Duration, Instant};
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinSet;

use tokio::io::AsyncReadExt;
use tracing::Instrument;
use tracing::{error, info, trace};

use crate::config::AuthUser;
use crate::error::SResult;
use crate::msgs::squic::{
    ConnStats, ExtOpcodeConn, ExtOpcodeUser, SQExtError, SQExtOpcode, UserStats,
};
use crate::{
    ProxyRequest,
    error::SError,
    msgs::{SDecode, SEncode, socks5::SocksAddr, squic::SQReq},
    quic::QuicConnection,
    squic::{handle_udp_recv_ctrl, handle_udp_send},
};

use super::{SQConn, SQConnStats, inbound::Unsplit};

#[derive(Clone)]
pub struct SQClientConn<C: QuicConnection> {
    pub sq_conn: SQConn<C>,
    pub bg_task: Arc<JoinSet<SResult<()>>>,
}
impl<T: QuicConnection> Deref for SQClientConn<T> {
    type Target = SQConn<T>;

    fn deref(&self) -> &Self::Target {
        &self.sq_conn
    }
}

/// Handling a proxy request and starting proxy task with given squic connection
#[hotpath::measure]
pub async fn handle_request<C: QuicConnection>(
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
pub(crate) async fn print_stats<C: QuicConnection>(
    sq_conn: &SQConn<C>,
    force: bool,
) -> SResult<()> {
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

    let downlink =
        match tokio::time::timeout(Duration::from_secs(10), get_peer_conn_stats(sq_conn)).await {
            Ok(Ok(Ok(stats))) => stats,
            _ => {
                trace!(
                    event = "recovery:peer_metrics_unavailable",
                    "failed to get peer conn stats. Api may not be implemented"
                );
                return Err(SError::ProtocolUnimpl);
            }
        };
    log_conn_stats(&downlink, "downlink");

    *sq_conn.stats.lock().await = Some(SQConnStats {
        uplink,
        downlink,
        time: Instant::now(),
        birth_time: sq_conn.birth_time,
    });
    Ok(())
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
