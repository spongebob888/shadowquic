# UDP FEC(Deprecated)
Add a UDP FEC support for UdpRecv/UdpSend trait. The encoding/decoding should be per SocksAddr.

It wraps the original UDP packet with FEC. The FEC always use systematic coding. For now, only consider
Reed-Solomon coding. The coding method is predetermined by users.

It should be general and independent of underlying traffic. The main usage is build upon unrelable extension of QUIC to proxy udp traffic, 
namely overstream is false.

The config should be in shadowquic experimental field and doesn't provide future compatibility:
```yaml
- type: shadowquic
  addr: xxx
  experimental:
    fec:
      type: reed-solomon
      n: 255
      k: 233
      flush-timeout: 10ms
```

The FEC HEADER format for source symlbol:

| RESERVED | SYMBOL_ID | BLOCK_ID | LEN |
|    u8    |    u8     |    u40   | u16 |

The RESERVED is always 0.

The FEC HEADER format for parity symbol:

| K_EFF | SYMBOL_ID | BLOCK_ID | LEN |
|  u8   |    u8     |    u40   | u16 |

For a RS(n,k) code book. symbol_id 0..k-1 is for source symbol and k,k+1,...,n-1 is for pairity code. The K_EFF is the effective number of
symbols in this block. BLOCK_ID will wraps to 0 after 2^40 - 1. Note that LEN field should be encoded

For small K_EFF, the effective parity symbol sent is :
              ⎛   ⎡       n - k⎤⎞
    m    = max⎜1, │K    · ─────│⎟
     eff      ⎝   │ EFF     k  │⎠
