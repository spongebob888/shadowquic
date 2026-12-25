#set par(justify: true)
#set heading(numbering: "1.")
#let protocol-table(columns, header-rows: (0,), ..cells) = {
  let cell-list = cells.pos()
  let cols-count = if type(columns) == array { columns.len() } else { columns }
  let styled-cells = cell-list
    .enumerate()
    .map(((i, cell)) => {
      let row = calc.floor(i / cols-count)
      if row in header-rows {
        cell
      } else {
        text(size: 0.85em, cell)
      }
    })
  table(
    columns: columns,
    align: center + horizon,
    fill: (col, row) => if row in header-rows { rgb("#f0f4f8") } else { none },
    stroke: 0.5pt + rgb("#d0d7de"),
    ..styled-cells
  )
}

= Introduction
*ShadowQUIC* is 0-RTT QUIC based proxy with SNI camouflage.

Shadowquic doesn't provide any authentication layer.
Authentication is provided by JLS protocol.

= Command
Each proxy request is started with a command carried by a bistream. Only client can initiate a command.


There are several types of command indicated by `CMD` field:
- `0x01` : TCP Connect
  #protocol-table(
    (1fr, 3fr),
    [*`CMD`*],
    [*`SOCKSADDR`*],
    [1],
    [Variable],
  )
- `0x03` : UDP Association over datagram extension
  #protocol-table(
    (1fr, 3fr),
    [*`CMD`*],
    [*`SOCKSADDR`*],
    [1],
    [Variable],
  )
  - The SOCKSADDR carries the binding address indicating which
    address and port client is listening on the remote. It is *NOT*
    the destination address.

- `0x04` : UDP Association over unistream
  #protocol-table(
    (1fr, 3fr),
    [*`CMD`*],
    [*`SOCKSADDR`*],
    [1],
    [Variable],
  )
- `0x05` : SunnyQUIC authentication
  #protocol-table(
    (1fr, 3fr),
    [*`CMD`*],
    [*`AUTH_HASH`*],
    [1],
    [64],
  )
- `0xFF` : Customized Extensions
  - User can customize protocol by adding 8 byte new opcode as subcommand
  #protocol-table(
    (1fr, 3fr),
    [*`CMD`*],
    [*`OPCODE`*],
    [1],
    [8],
  )

`SOCKSADDR` field is socks address format:
#protocol-table(
  (1fr, 2fr, 1fr),
  [*`ATYP`*],
  [*`ADDR`*],
  [*`PORT`*],
  [1],
  [Variable],
  [2],
)
- ATYP   address type of following address
  - IP V4 address: `0x01`
  - DOMAINNAME: `0x03`
  - IP V6 address: `0x04`
- ADDR       desired destination address
- PORT desired destination port in network octet
  order

== TCP Proxy
TCP Connect command is supported to proxy forward TCP connection.
=== TCP Connect

TCP proxy task is directed followed by TCP Connect command like _socks5_

== UDP Proxy
The UDP proxy scheme is greatly different from common protocol like TUIC/hysteria. The principle of design is to decrease datagram header size and reaches the *maximum MTU size*.

#import "@preview/cetz:0.5.0"

#figure(
  scale(83%, cetz.canvas(length: 1cm, {
    import cetz.draw: *

    let col-client = 2
    let col-proxy = 10
    let col-remote = 18

    // --- Participant boxes ---
    let box-w = 3
    let box-h = 0.8
    rect(
      (col-client - box-w / 2, 0.4),
      (col-client + box-w / 2, 0.4 + box-h),
      name: "client-box",
    )
    content("client-box", [*Client*])

    rect(
      (col-proxy - box-w / 2, 0.4),
      (col-proxy + box-w / 2, 0.4 + box-h),
      name: "proxy-box",
    )
    content("proxy-box", [*Proxy*])

    rect(
      (col-remote - box-w / 2, 0.4),
      (col-remote + box-w / 2, 0.4 + box-h),
      name: "remote-box",
    )
    content("remote-box", [*Remote*])

    // --- Lifelines ---
    let y-start = 0.0
    let y-end = -14.5
    set-style(stroke: (dash: "dashed", paint: gray))
    line((col-client, y-start), (col-client, y-end))
    line((col-proxy, y-start), (col-proxy, y-end))
    line((col-remote, y-start), (col-remote, y-end))
    set-style(stroke: black)

    // Helper to draw a message arrow with label
    let msg(y, from, to, label, style: "solid", color: black, lbl-anchor: "south") = {
      set-style(stroke: (paint: color, dash: style))
      line((from, y), (to, y), mark: (end: ">", fill: color))
      content(
        ((from + to) / 2, y + 0.3),
        anchor: lbl-anchor,
        padding: 0.1,
        label,
      )
      set-style(stroke: black)
    }

    // 1. UDP Associate command on bistream (control stream opens)
    let y = -1
    msg(y, col-client, col-proxy, text(size: 8pt)[CMD=0x03 | SOCKSADDR \ _(open control bistream)_], color: blue)

    // Note: control stream
    content(
      (col-client - 0, y - 0.5),
      anchor: "west",
      padding: 0.2,
      text(size: 7pt, fill: gray)[_control bistream stays open_],
    )

    // 2. Proxy binds remote UDP socket
    let y = -2.5
    msg(y, col-proxy, col-remote, text(size: 8pt)[Bind remote UDP socket], style: "dashed", color: gray)

    // 3. Client sends SOCKSADDR + CID for dest A on control stream
    let y = -4
    msg(y, col-client, col-proxy, text(size: 8pt)[SOCKSADDR(A) + CID=1 \ _(control stream)_], color: eastern)

    // 4. Client sends payload via datagram/unistream with CID
    let y = -5.5
    msg(y, col-client, col-proxy, text(size: 8pt)[CID=1 | Payload \ _(datagram / unistream)_], color: orange)

    // 5. Proxy forwards to remote dest A
    let y = -6.5
    msg(y, col-proxy, col-remote, text(size: 8pt)[UDP payload → dest A], color: orange)

    // 6. Remote responds
    let y = -7.8
    msg(y, col-remote, col-proxy, text(size: 8pt)[UDP reply from dest A], color: green)

    // 7. Proxy sends CID on control stream (server→client CID space)
    let y = -9
    msg(
      y,
      col-proxy,
      col-client,
      text(size: 8pt)[SOCKSADDR(A) + CID=1 \ _(control stream, server CID space)_],
      color: eastern,
    )

    // 8. Proxy sends payload back with CID
    let y = -10.2
    msg(y, col-proxy, col-client, text(size: 8pt)[CID=1 | Payload \ _(datagram / unistream)_], color: green)

    // 9. Another destination: client registers dest B
    let y = -11.5
    msg(y, col-client, col-proxy, text(size: 8pt)[SOCKSADDR(B) + CID=2 \ _(control stream)_], color: eastern)

    // 10. Client sends to dest B
    let y = -12.8
    msg(y, col-client, col-proxy, text(size: 8pt)[CID=2 | Payload \ _(datagram / unistream)_], color: orange)

    // 11. Proxy forwards to dest B
    let y = -13.3
    msg(y, col-proxy, col-remote, text(size: 8pt)[UDP payload → dest B], color: orange)

    // --- Close control stream note ---
    let y = -14.2
    content(
      ((col-client + col-proxy) / 2, y),
      padding: 0.2,
      text(size: 7pt, fill: red)[_control stream closed → UDP association terminated_],
    )
  })),
  caption: [UDP Association data transfer process. CID = 1 means `Context ID = 1`],
)


The design has heavily considerred #link("https://www.rfc-editor.org/rfc/rfc9298.html")[RFC 9298]
#protocol-table(
  (3fr, 2fr),
  [*`SOCKSADDR`*],
  [*`CONTEXT ID`*],
  [Variable],
  [2],
)
UDP Associate command is carried by bistream called *control stream*.
For each datagram received from local socket or remote socket a control header
consists of `SOCKSADDR` and `CONTEXT ID` is sent.
This control header is sent at least once for each new `CONTEXT ID`.
The `CONTEXT ID` is used to identify the datagram stream of this destination
(even for receiving the returning packet of destination server).

When receving datagram from destination, the destination address must be the same as sending address.
If outgoing packet is domain address type, the receving packet must use doamin as destination too. Resolved IP address is *NOT* allowed.

For each connection, implementation must maintain two `CONTEXT ID` spaces.
One is for client to server direction. The other is for server to client direction.
These two id spaces are independent.
The header of both direction is sent in the *same* control bistream.

*control stream* doesn't send payload.
The payload is carried by unistream or datagram extension chosen by user.
Control stream *MUST* remain alive during udp association task.

If control stream is terminated, the udp association task *must* also be terminated.

UDP Associate command associates a remote socket to local socket. For each
destination from a local socket the datagram will be asigned a `CONTEXT ID` which is in *one-to-one
corespondance* to four tuple: source udp ip:port and destination udp ip:port.

Each datagram payload will be prepended with a 2 bytes context ID.

For each datagram from local socket or remote socket the `SOCKSADDR` and
`CONTEXT ID` pair will be sent in the control stream. And `SOCKSADDR` and
`CONTEXT ID` pair will be sent *at least once* for each new `CONTEXT ID`.

=== Associate Over Stream
#protocol-table(
  (2fr, 1fr, 2fr, 1fr, 2fr, 1fr),
  [*`CONTEXT ID`*],
  [*`LEN`*],
  [*`PAYLOAD`*],
  [*`LEN`*],
  [*`PAYLOAD`*],
  [*`...`*],
  [2],
  [2],
  [Variable],
  [2],
  [Variable],
  [...],
)

If the datagram is carried by QUIC unistream, a 2 byte length tag is prepended to the payload. For the following datagram with the same context id, unistream could be reused,
and context id is not needed to be sent. Only LEN field and PAYLOAD will be sent.
Namely for each unistream, CONTEXT ID is sent only once right after this stream is opened,

=== Associate Over Datagram
#protocol-table(
  (1fr, 2fr),
  [*`CONTEXT ID`*],
  [*`PAYLOAD`*],
  [2],
  [Variable],
)
If datagrams are carried by QUIC datagram extension, the payload is sent directly without length field (only with `Context ID`).


= SunnyQUIC
*SunnyQUIC* is the twin protocol of *ShadowQUIC*. It is nearly the same as *ShadowQUIC*. The only
difference is that *SunnyQUIC* gives up JLS layer and provide a QUIC layer authentication.
The underlying connection is native QUIC connection.

== Authentication
SunnyQUIC adds a new _authentication_ command. The command is carried by the bistream.

#protocol-table(
  (1fr, 3fr),
  [*`CMD`*],
  [*`AUTH_HASH`*],
  [1],
  [64],
)
The `CMD` field is `0x5` for authentication command, The `AUTH_HASH` field is truncated 64byte hash:
`SHA256(username:password)[0..64]`

For client, the authentication command can be issued in parallel with other proxy commands.

For server, it should block any commands until authentication is finished. If authentication fails, server should terminate the connection.


= Custom commands
In order to provide flexiblity, we define `0xFF` to be _customized extensions_. Users can define their own subcommand to extend protocol usage.

== Subcommand `OPCODE`
Here is the list of supported subcommands
- `Conn(0x1)`: connection subcommand, used to deal with per connection operation.
- `User(0x2)`: user managerment subcommand, used to deal with per user operation.
- `FEC(0x3)`: connection level FEC subcommand see @fec_subcommand

=== `Conn` Subcommand
`Conn` subcommand can accept one byte parameter, Here 0x0 means GetConnStats. The stream will return QUIC connection stats in this bistream.

#protocol-table(
  (1fr, 1fr, 1fr),
  [*`CMD(0xff)`*],
  [*`OPCODE(0x1)`*],
  [*`GetConnStats(0x0)`*],
  [1],
  [8],
  [1],
)

The response can be expressed by RUST data struct,```rust Result<ConnStats, ExtError>```:
```rust
pub struct ConnStats {
    /// The length of the this data, 8+8+8+2+8*5=66
    pub len: u32,
    pub lost_packets: u64,
    pub sent_packets: u64,
    /// In unit of milliseconds
    pub rtt: f64,
    pub current_mtu: u16,
    /// FEC source symbols received on the connection
    pub rx_source_symbols: u64,
    /// FEC source symbols reconstructed from repair symbols
    pub rx_recovered_symbols: u64,
    /// FEC repair symbols received on the connection
    pub rx_repair_symbols: u64,
    /// FEC source symbols sent on the connection
    pub tx_source_symbols: u64,
    /// FEC repair symbols sent on the connection
    pub tx_repair_symbols: u64,
}
/// 1 byte tag for enum variant
#[repr(u8)]
pub enum SQExtError {
    NotAvailable = 0x0,
}

/// 1 byte tag for enum variant
#[repr(u8)]
pub enum Result<ConnStats, ExtError> {
  Ok(ConnStats)=0x0,
  Err(ExtError)=0x1,
}
```

Note that the length of `ConnStats` is encoded in u32 and prepended to the message content. The length field is mainly for future compatibility

Here is the serialized bytes stream of response ```rust Ok(ConnStats)```

#protocol-table(
  (1fr, 1fr, 1fr, 1fr, 1fr, 1fr),
  header-rows: (0, 2),
  [*`Ok(0x0)`*],
  [*`len(0x42)`*],
  [*`lost_packets`*],
  [*`sent_packets`*],
  [*`rtt`*],
  [*`current_mtu`*],
  [1],
  [4],
  [8],
  [8],
  [8],
  [2],
  [*`rx_​source_​symbols`*],
  [*`rx_​recovered_​symbols`*],
  [*`rx_​repair_​symbols`*],
  [*`tx_​source_​symbols`*],
  [*`tx_​repair_​symbols`*],
  [],
  [8],
  [8],
  [8],
  [8],
  [8],
  [],
)
=== `User` Subcommand
`User` subcommand is used for runtime user management and per-user
statistics. The subcommand is only available to authenticated users whose
username starts with `admin`.

All `User` requests use the following prefix:

#protocol-table(
  (1fr, 1fr, 1fr, 3fr),
  [*`CMD(0xff)`*],
  [*`OPCODE(0x2)`*],
  [*`USER OPCODE`*],
  [*`PAYLOAD`*],
  [1],
  [8],
  [1],
  [Variable],
)

The supported `USER OPCODE` values are:

#protocol-table(
  (1fr, 2fr, 3fr, 3fr),
  [*Opcode*],
  [*Name*],
  [*Payload*],
  [*Response*],
  [`0x0`],
  [`AddUser`],
  [`AuthUser`],
  [`Result<(), SQExtError>`],
  [`0x1`],
  [`RemoveUser`],
  [`UserName`],
  [`Result<(), SQExtError>`],
  [`0x2`],
  [`ListUsers`],
  [Empty],
  [`Result<Vec<UserName>, SQExtError>`],
  [`0x3`],
  [`GetUserStats`],
  [`UserName`],
  [`Result<UserStats, SQExtError>`],
  [`0x4`],
  [`KillUserConn`],
  [`UserName`],
  [`Result<(), SQExtError>`],
  [`0x5`],
  [`GetAllStats`],
  [Empty],
  [`Result<Vec<UserStats>, SQExtError>`],
  [`0x6`],
  [`ClearUserStats`],
  [`UserName`],
  [`Result<(), SQExtError>`],
  [`0x7`],
  [`ClearAllStats`],
  [Empty],
  [`Result<(), SQExtError>`],
)

`AuthUser` contains two strings:

#protocol-table(
  (2fr, 3fr, 2fr, 3fr),
  [*`USERNAME_LEN`*],
  [*`USERNAME`*],
  [*`PASSWORD_LEN`*],
  [*`PASSWORD`*],
  [4],
  [Variable],
  [4],
  [Variable],
)

`UserName` is encoded as a string:

#protocol-table(
  (1fr, 3fr),
  [*`LEN`*],
  [*`UTF-8 BYTES`*],
  [4],
  [Variable],
)

`Vec<T>` is encoded as a 4 byte item count followed by each encoded item:

#protocol-table(
  (1fr, 2fr, 2fr, 1fr),
  [*`COUNT`*],
  [*`ITEM 0`*],
  [*`ITEM 1`*],
  [*`...`*],
  [4],
  [Variable],
  [Variable],
  [...],
)

The response uses the same one byte `Result` tag as `Conn` subcommand:
`Ok` is `0x0` and `Err` is `0x1`. `Result<(), SQExtError>` successful
response therefore contains only one byte `0x0`.

`SQExtError` is encoded as:

#protocol-table(
  (1fr, 2fr, 3fr),
  [*Tag*],
  [*Name*],
  [*Payload*],
  [`0x0`],
  [`NotAvailable`],
  [Empty],
  [`0x1`],
  [`PermissionDenied`],
  [Empty],
  [`0x2`],
  [`NotFound`],
  [Empty],
  [`0xff`],
  [`Other`],
  [`String`],
)

When the caller is not an admin user, the server returns
`Err(PermissionDenied)`. When the server has no user manager implementation,
the server returns `Err(NotAvailable)`. Removing, querying stats for, or
killing connections of a missing user returns `Err(NotFound)`.

`UserStats` is a size-tagged struct. A 4 byte payload length is prepended for
future compatibility. The current payload length is `56 + username byte length`.

#protocol-table(
  (1fr, 1fr, 1fr, 1fr, 1fr),
  header-rows: (0, 2),
  [*`LEN`*],
  [*`tcp_sent`*],
  [*`tcp_recv`*],
  [*`udp_sent`*],
  [*`udp_recv`*],
  [4],
  [8],
  [8],
  [8],
  [8],
  [*`tcp_conns`*],
  [*`udp_conns`*],
  [*`conn_num`*],
  [*`username`*],
  [],
  [8],
  [8],
  [4],
  [String MSG LEN],
  [],
)

Here is the serialized bytes stream of response
```rust Ok(UserStats)```:

#protocol-table(
  (1fr, 1fr, 1fr, 1fr, 1fr),
  header-rows: (0, 2),
  [*`Ok(0x0)`*],
  [*`LEN`*],
  [*`tcp_sent`*],
  [*`tcp_recv`*],
  [*`udp_sent`*],
  [1],
  [4],
  [8],
  [8],
  [8],
  [*`udp_recv`*],
  [*`tcp_conns`*],
  [*`udp_conns`*],
  [*`conn_num`*],
  [*`username`*],
  [8],
  [8],
  [8],
  [4],
  [String MSG LEN],
)

All integers and `f64` values are encoded in network byte order.

= Quic Layer FEC
ShadowQUIC extends QUIC stack with FEC support. It uses Reed-Solomon over GF(256) coding to overcome packet loss, improve latency and throughput in bad network.
This is especially useful for proxy udp traffic since they can not be boosted by QUIC congestion controller
 like BBR or Brutal CC commonly used in TCP proxy.

The draft has referred #link("https://datatracker.ietf.org/doc/draft-zheng-quic-fec-extension/04/")[FEC Extension for QUIC]. But we don't provide any compatibility with it.

We build our own FEC extension for some reasons:
- zheng's extension negotiate FEC in transport parameters. We don't want to expose out intention of to observers.
  The FEC negotiation is performed by shadowquic extension opcode in application level.
- We only support Reed-Solomon code.
- We simplified the FEC frame to decrease MTU overhead to 8 bytes.

We extend three QUIC frams:
- `SRC_SYMBOL_ID` frame: carrying the symbol id and block it. It is appended in the tail of a QUIC packet and MUST be the last frame of packet except padding.
  zero padding is allowed after SY_SYMBOL_ID. 
  It doesn't carry any payload. The payload is encoded in normal QUIC frame. Type id is 0x3f01(quic varint).
  To make a source symbol recoverable, the frame(Stream Frame or Datagram Frame) protected by FEC MUST has an explicit length.
  Namely, `LEN` bit MUST be 1 in frame header.
- `REPAIR_SYMBOL` frame: carrying the parity symbol and its head(including payload). It uses type id 0x3d
- `REPAIR_ACK` frame: Used for acking the whole block that is recovered. It uses type id 0x3f02.

Recovered packet doesn't incur any retransmission but doesn't make congestion controller regarding it as an ack either.
Only Stream Frame and Datagram Frame can be recovered, other frames are discarded even recovered.

The whole FEC logic is in plain text before encryption. Only 1RTT packet can be FEC protected.

== Super Parameters
Supper parameters are predetermined and shared by both peer including:
- `N`,`K`, `RS(N,K)` parameter. Since shortening and puncture may all be adopted, the `K_EFF` and `R_EFF` may change during one connection to adjust coding rate.
- Flush timeout.

== `SRC_SYMBOL_ID` Frame
```
SRC_SYMBOL_ID Frame {
  Type (i) = 0x3f01,
  Symbol ID (1),
  Block ID (5),
}

```
It has a fixed size of 8 Byte indicating an 8 byte overhead on MTU size. `Block ID` can be wrapped back if exceeding the max value. Only zero padding is allowed
after SRC_SYMBOL_ID within a packet.

If, we can't collect enough number of packets for encoding, send only K_EFF source symbols and regarding remaining K_EFF,K_EFF+1, K-1, as conceptionally zero.
Also, only sending R_EFF number of REPAIR_SYMBOL frame.

    $ #raw("R_EFF")  = max(1, ceil(#raw("K_EFF") dot (N-K)/K )) $

A peer can also adjust its `R_EFF` to suite its redundancy to the true packet loss rate.

== `REPAIR_SYMBOL`
```
REPAIR_SYMBOL Frame {
  Type (i) = 0x3d,
  K_EFF (1),
  Symbol ID (1),
  Block ID (5),
  Payload,
}
```
The `K_EFF` is the effective number of symbols. The remaining symbols from `K_EFF`, `K_EFF+1`,...,`N-1` is conceptionally zero.
`REPAIR_SYMBOL` payload has no length field. It extends to the end of packet. But zero padding is still allowed.

NEVER retransmit a `REPAIR_SYMBOL` and for simplicity, `REPAIR_SYMBOL` always occupys one packet.
Trailing zero doesn't affect decoding so zero padding is allowed for `REPAIR_SYMBOL` packet. 

`REPAIR_SYMBOL` may exceed MTU size due to Packet Number Length change or MTU change within a block. In such a case it should be discarded.

== `REPAIR_ACK`
`REPAIR_ACK` frame is used for ACK a recovered block. For RS decoding, recovering logic always recovers the whole block.
The `REPAIR_ACK` notify the sender this.
```
REPAIR_ACK Frame {
  Type (i) = 0x3f02,
  Block ID (5),
}
```


== Application Level Negotiation <fec_subcommand>
 We use `FEC(0x3)` subcommand to negotiate FEC parameters. Each peer can has its own inital FEC parameter and the
 client could advertise its own tx/rx `FEC` configurations.

 #protocol-table(
  (1fr, 1fr, 1fr,1fr),
  [*`CMD(0xff)`*],
  [*`FEC(0x3)`*],
  [*`Advertize(0x0)`*],
  [*`FECParameter`*],
  [1],
  [8],
  [1],
  [18],
)
```rust
pub struct FECParameter {
    /// The length of the this data, 14
    pub len: u32,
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
```
$n = 0$ indicating FEC is disabled. $1 <= k <= n-1$, `adaptive` is a bool value, nonzero indicating adaptive redundancy
is used, `flush_timeout` is the maximum wait time in milliseconds before sealing an incomplete source block.

The server reponds with `Result<FECParameter, SQExtError>`. Both the request and response represent `tx` and `rx` from the client's perspective (`tx` is client-to-server, `rx` is server-to-client). Similarly, $n=0$ in the response means FEC is rejected and
disabled by the server.

Note that tx/rx are independent: enabling/disabling FEC and using predetermined initial FEC vs. application-level negotiation are configured independently for each direction.

Negotiation Steps:
1. Each peer could send FEC protected packet after handshake in 1RTT data. In this case, FEC parameters must be
 predetermined by both peer.
2. Client could advertise FEC parameters for TX/RX. The server will respond it with its acknowledged FEC parameters in
 2 ways:
 a. Accept, respond the parameters the server used
 b. Reject, the FEC is disabled by the server

During the life of one connection, it is NOT allowed to change `FECParameter`. And once FEC is enabled, it is not allowed
to turn it off.

If the peer receives FEC protected packet before enabled, it should be contained.

== Adaptive Redundancy(TO BE DONE)
Sender can use shortening and puncture to change redundancy adaptively.
