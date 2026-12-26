use std::sync::Arc;

use crate::UserName;
use crate::error::{SError, SResult};

use super::socks5::SocksAddr;
use super::{SDecode, SEncode};
use crate::config::AuthUser;
use shadowquic_macros::{SDecode, SEncode};
use tokio::io::{AsyncRead, AsyncReadExt};

pub static SUNNY_QUIC_AUTH_LEN: usize = 64;
pub(crate) type SunnyCredential = Arc<[u8; SUNNY_QUIC_AUTH_LEN]>;

pub const SQ_REQ_CONNECT: u8 = 0x1;
pub const SQ_REQ_BIND: u8 = 0x2;
pub const SQ_REQ_ASSOCIATE_OVER_DATAGRAM: u8 = 0x3;
pub const SQ_REQ_ASSOCIATE_OVER_STREAM: u8 = 0x4;
pub const SQ_REQ_AUTHENTICATE: u8 = 0x5;
pub const SQ_REQ_EXTENSION: u8 = 0xFF;

#[derive(PartialEq)]
#[repr(u8)]
#[derive(SEncode, SDecode)]
pub enum SQReq {
    SQConnect(SocksAddr) = SQ_REQ_CONNECT,
    SQBind(SocksAddr) = SQ_REQ_BIND,
    SQAssociatOverDatagram(SocksAddr) = SQ_REQ_ASSOCIATE_OVER_DATAGRAM,
    SQAssociatOverStream(SocksAddr) = SQ_REQ_ASSOCIATE_OVER_STREAM,
    SQAuthenticate(SunnyCredential) = SQ_REQ_AUTHENTICATE,
    SQExtension(SQExtOpcode) = SQ_REQ_EXTENSION,
}

impl SQReq {
    pub async fn decode_tag<T: AsyncRead + Unpin + Send>(s: &mut T) -> SResult<u8> {
        u8::decode(s).await
    }
    pub async fn decode_with_tag<T: AsyncRead + Unpin + Send>(tag: u8, s: &mut T) -> SResult<Self> {
        let prefix = [tag];
        let mut s = prefix.chain(s);
        Self::decode(&mut s).await
    }
}

#[derive(PartialEq)]
#[repr(u64)]
#[derive(SEncode, SDecode)]
/// SQ Extention Opcode
pub enum SQExtOpcode {
    /// Connection related opcode
    Conn(ExtOpcodeConn) = 0x1,
    /// User related opcode
    User(ExtOpcodeUser) = 0x2,
    /// Connection-level FEC opcode
    Fec(ExtOpcodeFec) = 0x3,
}
#[derive(PartialEq)]
#[repr(u8)]
#[derive(SEncode, SDecode)]
pub enum ExtOpcodeConn {
    /// Get connection stats
    GetConnStats = 0x0,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
#[repr(u8)]
#[derive(SEncode, SDecode)]
pub enum ExtOpcodeFec {
    /// Advertise client TX/RX FEC parameters
    Advertise(FECParameter) = 0x0,
    /// Get per-connection FEC counters from the server's perspective
    GetFECStats = 0x1,
}

pub const FEC_PARAMETER_VERSION: u8 = 0x1;

#[derive(PartialEq, Eq, SEncode, SDecode, Clone, Copy, Debug)]
#[size_tag]
pub struct FECParameter {
    /// 0x1 for now
    pub version: u8,
    pub tx_n: u8,
    pub tx_k: u8,
    pub tx_adaptive: u8,
    /// In unit of milliseconds
    pub tx_flush_timeout: u32,
    pub rx_n: u8,
    pub rx_k: u8,
    pub rx_adaptive: u8,
    /// In unit of milliseconds
    pub rx_flush_timeout: u32,
}

impl Default for FECParameter {
    fn default() -> Self {
        Self {
            version: FEC_PARAMETER_VERSION,
            tx_n: 0,
            tx_k: 0,
            tx_adaptive: 0,
            tx_flush_timeout: 0,
            rx_n: 0,
            rx_k: 0,
            rx_adaptive: 0,
            rx_flush_timeout: 0,
        }
    }
}

impl FECParameter {
    pub fn has_any_enabled(&self) -> bool {
        self.tx_n > 0 || self.rx_n > 0
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != FEC_PARAMETER_VERSION {
            return Err("unsupported FEC parameter version: require 0x1");
        }
        if self.tx_n > 0 && (self.tx_k == 0 || self.tx_k >= self.tx_n) {
            return Err("invalid TX FEC parameters: require 1 <= k < n <= 255");
        }
        if self.rx_n > 0 && (self.rx_k == 0 || self.rx_k >= self.rx_n) {
            return Err("invalid RX FEC parameters: require 1 <= k < n <= 255");
        }
        Ok(())
    }
}
#[derive(PartialEq, SEncode, SDecode, Clone, Debug)]
#[cfg_attr(feature = "restful-api", derive(serde::Serialize))]
#[size_tag] // size tag allow future compatibility by prefixing a size field before the content, so that decoder can skip unknown opcode content based on the size field.
pub struct ConnStats {
    pub lost_packets: u64,
    pub sent_packets: u64,
    /// In unit of milliseconds
    pub rtt: f64,
    pub current_mtu: u16,
}

#[derive(PartialEq, Eq, SEncode, SDecode, Clone, Copy, Debug, Default)]
#[cfg_attr(feature = "restful-api", derive(serde::Serialize))]
#[size_tag]
pub struct FECStats {
    pub rx_source_symbols: u64,
    pub rx_recovered_symbols: u64,
    pub rx_repair_symbols: u64,
    pub tx_source_symbols: u64,
    pub tx_repair_symbols: u64,
}

#[derive(PartialEq)]
#[repr(u8)]
#[derive(SEncode, SDecode)]
pub enum ExtOpcodeUser {
    AddUser(AuthUser) = 0x0,
    RemoveUser(UserName) = 0x1,
    ListUsers = 0x2,
    GetUserStats(UserName) = 0x3,
    KillUserConn(UserName) = 0x4,
    GetAllStats = 0x5,
    ClearUserStats(UserName) = 0x6,
    ClearAllStats = 0x7,
}
#[derive(PartialEq)]
#[repr(u8)]
#[derive(SEncode, SDecode, Debug)]
pub enum SQExtError {
    NotAvailable = 0x0,
    PermissionDenied = 0x1,
    NotFound = 0x2,
    Other(String) = 0xFF,
}

#[derive(PartialEq, SEncode, SDecode, Default)]
#[size_tag]
pub struct UserStats {
    pub tcp_sent: u64,
    pub tcp_recv: u64,
    pub udp_sent: u64,
    pub udp_recv: u64,
    pub tcp_conns: u64,
    pub udp_conns: u64,
    /// Number of online connections, equal to devices connected.
    pub conn_num: u32,
    /// User these stats belong to. Added in v0.3.11
    pub username: UserName,
}

#[derive(SEncode, SDecode)]
pub struct SQUdpControlHeader {
    pub dst: SocksAddr,
    pub id: u16, // id is one to one coresponance a udpsocket and proxy dst
}

#[derive(SEncode, SDecode)]
pub struct SQPacketStreamHeader {
    pub id: u16, // id is one to one coresponance a udpsocket and proxy dst
    pub len: u16,
}

#[derive(SEncode, SDecode, Clone)]
pub struct SQPacketDatagramHeader {
    pub id: u16, // id is one to one coresponance a udpsocket and proxy dst
}

#[tokio::test]
async fn test_encode_req() {
    let req = SQReq::SQAuthenticate(Arc::new([1u8; SUNNY_QUIC_AUTH_LEN]));
    let buf = vec![0u8; 1 + SUNNY_QUIC_AUTH_LEN];
    let mut cursor = std::io::Cursor::new(buf);
    req.encode(&mut cursor).await.unwrap();
    assert_eq!(cursor.into_inner()[0], 0x5);
}

#[tokio::test]
async fn test_macro_expand_req() {
    const TEST_CONST: u8 = 89;
    #[repr(u8)]
    #[derive(SDecode, SEncode, PartialEq)]
    #[allow(dead_code)]
    pub enum Cmd {
        Connect,
        Bind = 0x8,
        AssociatOverDatagram,
        AssociatOverStream = TEST_CONST,
        Authenticate,
    }
}

#[tokio::test]
async fn conn_stats_wire_format_accepts_legacy_payload() {
    let stats = ConnStats {
        lost_packets: 1,
        sent_packets: 2,
        rtt: 3.5,
        current_mtu: 1200,
    };
    let mut expected = vec![0, 0, 0, 0, 0x1a];
    expected.extend_from_slice(&1u64.to_be_bytes());
    expected.extend_from_slice(&2u64.to_be_bytes());
    expected.extend_from_slice(&3.5f64.to_be_bytes());
    expected.extend_from_slice(&1200u16.to_be_bytes());

    let mut response = Vec::new();
    Ok::<_, SQExtError>(stats.clone())
        .encode(&mut response)
        .await
        .unwrap();
    assert_eq!(response, expected);

    let mut legacy = expected.clone();
    legacy[4] = 0x42;
    legacy.extend_from_slice(&[0xaa; 40]);
    for packet in [expected, legacy] {
        let mut bytes = packet.as_slice();
        let decoded = Result::<ConnStats, SQExtError>::decode(&mut bytes)
            .await
            .unwrap();
        assert_eq!(decoded, Ok(stats.clone()));
        assert!(bytes.is_empty());
    }
}

#[tokio::test]
async fn fec_stats_wire_format() {
    let req = SQReq::SQExtension(SQExtOpcode::Fec(ExtOpcodeFec::GetFECStats));
    let mut encoded = Vec::new();
    req.encode(&mut encoded).await.unwrap();
    assert_eq!(encoded, [0xff, 0, 0, 0, 0, 0, 0, 0, 0x03, 0x01]);
    assert!(SQReq::decode(&mut encoded.as_slice()).await.unwrap() == req);

    let stats = FECStats {
        rx_source_symbols: 1,
        rx_recovered_symbols: 2,
        rx_repair_symbols: 3,
        tx_source_symbols: 4,
        tx_repair_symbols: 5,
    };
    let mut expected = vec![0, 0, 0, 0, 0x28];
    for counter in 1u64..=5 {
        expected.extend_from_slice(&counter.to_be_bytes());
    }
    let mut response = Vec::new();
    Ok::<_, SQExtError>(stats)
        .encode(&mut response)
        .await
        .unwrap();
    assert_eq!(response, expected);
    let decoded = Result::<FECStats, SQExtError>::decode(&mut expected.as_slice())
        .await
        .unwrap();
    assert_eq!(decoded, Ok(stats));
}

#[tokio::test]
async fn test_fec_advertise_wire_format_and_compat() {
    let param = FECParameter {
        version: FEC_PARAMETER_VERSION,
        tx_n: 255,
        tx_k: 233,
        tx_adaptive: 0,
        tx_flush_timeout: 15,
        rx_n: 12,
        rx_k: 8,
        rx_adaptive: 0,
        rx_flush_timeout: 25,
    };
    assert!(param.validate().is_ok());

    let req = SQReq::SQExtension(SQExtOpcode::Fec(ExtOpcodeFec::Advertise(param)));
    let mut encoded = Vec::new();
    req.encode(&mut encoded).await.unwrap();

    // 1 (CMD=0xff) + 8 (OPCODE=0x3) + 1 (Advertise=0x0) + 4 (len=15) + 15 (payload) = 29 bytes
    assert_eq!(encoded.len(), 29);
    assert_eq!(encoded[0], 0xff);
    assert_eq!(&encoded[1..9], &3u64.to_be_bytes());
    assert_eq!(encoded[9], 0x00);
    assert_eq!(&encoded[10..14], &15u32.to_be_bytes());
    assert_eq!(encoded[14], FEC_PARAMETER_VERSION);
    assert_eq!(&encoded[15..18], &[255, 233, 0]);
    assert_eq!(&encoded[18..22], &15u32.to_be_bytes());
    assert_eq!(&encoded[22..25], &[12, 8, 0]);
    assert_eq!(&encoded[25..29], &25u32.to_be_bytes());

    let mut cursor = std::io::Cursor::new(encoded);
    let decoded = SQReq::decode(&mut cursor).await.unwrap();
    assert!(decoded == req);

    // Response round-trip: Ok(FECParameter)
    let resp: Result<FECParameter, SQExtError> = Ok(param);
    let mut resp_bytes = Vec::new();
    resp.encode(&mut resp_bytes).await.unwrap();
    assert_eq!(resp_bytes.len(), 1 + 19);
    assert_eq!(resp_bytes[0], 0x00);
    let decoded_resp =
        Result::<FECParameter, SQExtError>::decode(&mut std::io::Cursor::new(resp_bytes))
            .await
            .unwrap();
    assert_eq!(decoded_resp, Ok(param));

    // Size-tag forward compatibility: trailing bytes ignored.
    let mut extended = Vec::new();
    17u32.encode(&mut extended).await.unwrap();
    extended.push(FEC_PARAMETER_VERSION);
    extended.extend_from_slice(&[10, 8, 0]);
    extended.extend_from_slice(&12u32.to_be_bytes());
    extended.extend_from_slice(&[6, 4, 0]);
    extended.extend_from_slice(&30u32.to_be_bytes());
    extended.extend_from_slice(&[0xaa, 0xbb]);
    let compat = FECParameter::decode(&mut std::io::Cursor::new(extended))
        .await
        .unwrap();
    assert_eq!(
        compat,
        FECParameter {
            version: FEC_PARAMETER_VERSION,
            tx_n: 10,
            tx_k: 8,
            tx_adaptive: 0,
            tx_flush_timeout: 12,
            rx_n: 6,
            rx_k: 4,
            rx_adaptive: 0,
            rx_flush_timeout: 30,
        }
    );

    // Invalid version and dimension checks
    for bad_version in [0u8, 2u8, 0xff] {
        assert!(
            FECParameter {
                version: bad_version,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        FECParameter {
            tx_n: 10,
            tx_k: 0,
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        FECParameter {
            tx_n: 10,
            tx_k: 10,
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        FECParameter {
            rx_n: 5,
            rx_k: 6,
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}
