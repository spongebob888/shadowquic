use std::{collections::HashMap, sync::Arc, time::Duration};

use bytes::{BufMut, Bytes, BytesMut};
use tokio::time::Instant;
use tracing::debug;

use crate::{error::SError, msgs::socks5::SocksAddr};

use super::reed_solomon::{ReedSolomonCodebook, mul_add_slice, mul_slice};

/// Unencoded metadata prefix of the FEC header: `RESERVED_OR_KEFF (u8) | SYMBOL_ID (u8) | BLOCK_ID (u40)`.
const FEC_META_LEN: usize = 7;

/// Wire length of the FEC header: `RESERVED_OR_KEFF (u8) | SYMBOL_ID (u8) | BLOCK_ID (u40) | LEN (u16)`.
pub const FEC_HEADER_LEN: usize = FEC_META_LEN + 2;

/// Maximum 40-bit block identifier (`2^40 - 1`), after which `BLOCK_ID` wraps to `0`.
pub const MAX_BLOCK_ID: u64 = (1u64 << 40) - 1;

const BLOCK_ID_HALF: u64 = 1u64 << 39;
const COMPLETED_WINDOW: u64 = 128;
const MAX_ACTIVE_BLOCKS_PER_ADDR: usize = 32;
const MAX_TRACKED_ADDRS: usize = 4096;

/// Effective number of parity symbols emitted for a block with `k_eff` source symbols:
/// `m_eff = max(1, ceil(k_eff * (n - k) / k))`.
#[inline]
pub fn effective_parity_count(n: u8, k: u8, k_eff: u8) -> u8 {
    debug_assert!(k > 0 && k < n && k_eff > 0 && k_eff <= k);
    let numerator = (k_eff as u32) * ((n - k) as u32);
    numerator.div_ceil(k as u32).max(1) as u8
}

#[inline]
fn encode_u40_be(block_id: u64) -> [u8; 5] {
    let be = (block_id & MAX_BLOCK_ID).to_be_bytes();
    [be[3], be[4], be[5], be[6], be[7]]
}

#[inline]
fn decode_u40_be(bytes: &[u8]) -> u64 {
    let mut be = [0u8; 8];
    be[3..8].copy_from_slice(&bytes[..5]);
    u64::from_be_bytes(be)
}

pub(crate) fn encode_source_packet(
    payload: &Bytes,
    symbol_id: u8,
    block_id: u64,
) -> Result<Bytes, SError> {
    let len_u16 = u16::try_from(payload.len()).map_err(|_| SError::ProtocolViolation)?;
    let mut buf = BytesMut::with_capacity(FEC_HEADER_LEN + payload.len());
    buf.put_u8(0); // RESERVED is always 0 for source symbols.
    buf.put_u8(symbol_id);
    buf.put_slice(&encode_u40_be(block_id));
    buf.put_u16(len_u16);
    buf.extend_from_slice(payload);
    Ok(buf.freeze())
}

pub(crate) fn encode_parity_packets(
    codebook: &ReedSolomonCodebook,
    coded_sources: &[Bytes],
    block_id: u64,
) -> Vec<Bytes> {
    debug_assert!(!coded_sources.is_empty() && coded_sources.len() <= codebook.k() as usize);
    let k_eff = coded_sources.len() as u8;
    let m_eff = effective_parity_count(codebook.n(), codebook.k(), k_eff) as usize;
    let max_coded_len = coded_sources.iter().map(Bytes::len).max().unwrap_or(2);
    let block_bytes = encode_u40_be(block_id);

    let mut out = Vec::with_capacity(m_eff);
    for j in 0..m_eff {
        let mut buf = BytesMut::zeroed(FEC_META_LEN + max_coded_len);
        buf[0] = k_eff;
        buf[1] = codebook.k() + (j as u8);
        buf[2..FEC_META_LEN].copy_from_slice(&block_bytes);

        let coded_dst = &mut buf[FEC_META_LEN..];
        for (i, src) in coded_sources.iter().enumerate() {
            let coeff = codebook.parity_coeff(j, i);
            mul_add_slice(&mut coded_dst[..src.len()], src, coeff);
        }
        out.push(buf.freeze());
    }
    out
}

struct AddrEncoderState {
    next_block_id: u64,
    /// Each entry is the contiguous `[LEN (2B) | PAYLOAD]` slice (`pkt[FEC_META_LEN..]`).
    coded_sources: Vec<Bytes>,
    deadline: Option<Instant>,
    last_used_tick: u64,
}

impl AddrEncoderState {
    fn new(k: u8, tick: u64) -> Self {
        Self {
            next_block_id: 0,
            coded_sources: Vec::with_capacity(k as usize),
            deadline: None,
            last_used_tick: tick,
        }
    }

    fn flush_block(&mut self, codebook: &ReedSolomonCodebook) -> Vec<Bytes> {
        if self.coded_sources.is_empty() {
            self.deadline = None;
            return Vec::new();
        }
        let block_id = self.next_block_id;
        let parities = encode_parity_packets(codebook, &self.coded_sources, block_id);
        self.coded_sources.clear();
        self.deadline = None;
        self.next_block_id = (block_id + 1) & MAX_BLOCK_ID;
        parities
    }
}

/// An encoded FEC wire packet along with whether it is a parity symbol.
#[derive(Clone, Debug)]
pub(crate) struct EncodedPacket {
    pub bytes: Bytes,
    pub is_parity: bool,
}

/// Output of decoding a single incoming FEC wire packet.
#[derive(Debug, Default)]
pub(crate) struct DecodeOutput {
    pub packets: Vec<Bytes>,
    pub source_received: u64,
    pub source_recovered: u64,
}

/// Per-`SocksAddr` systematic FEC encoder.
pub(crate) struct MultiAddrFecEncoder {
    codebook: Arc<ReedSolomonCodebook>,
    flush_timeout: Duration,
    addrs: HashMap<SocksAddr, AddrEncoderState>,
    tick: u64,
}

impl MultiAddrFecEncoder {
    pub fn new(codebook: Arc<ReedSolomonCodebook>, flush_timeout: Duration) -> Self {
        Self {
            codebook,
            flush_timeout,
            addrs: HashMap::new(),
            tick: 0,
        }
    }

    /// Encode one outgoing UDP payload for `addr`, returning the systematic source symbol
    /// immediately and, if the block reaches `k` symbols (or `flush_timeout` is zero),
    /// the generated parity symbols as well.
    pub fn encode(
        &mut self,
        payload: Bytes,
        addr: &SocksAddr,
        now: Instant,
    ) -> Result<Vec<EncodedPacket>, SError> {
        if payload.len() > u16::MAX as usize {
            return Err(SError::ProtocolViolation);
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if !self.addrs.contains_key(addr) && self.addrs.len() >= MAX_TRACKED_ADDRS {
            self.prune_oldest_idle();
        }
        let k = self.codebook.k();
        let state = self
            .addrs
            .entry(addr.clone())
            .or_insert_with(|| AddrEncoderState::new(k, tick));
        state.last_used_tick = tick;

        let symbol_id = state.coded_sources.len() as u8;
        let block_id = state.next_block_id;
        let src_packet = encode_source_packet(&payload, symbol_id, block_id)?;
        state.coded_sources.push(src_packet.slice(FEC_META_LEN..));

        let src_encoded = EncodedPacket {
            bytes: src_packet,
            is_parity: false,
        };
        if state.coded_sources.len() == k as usize || self.flush_timeout.is_zero() {
            let parities = state.flush_block(&self.codebook);
            let mut out = Vec::with_capacity(1 + parities.len());
            out.push(src_encoded);
            out.extend(parities.into_iter().map(|bytes| EncodedPacket {
                bytes,
                is_parity: true,
            }));
            Ok(out)
        } else {
            if symbol_id == 0 {
                state.deadline = Some(now + self.flush_timeout);
            }
            Ok(vec![src_encoded])
        }
    }

    pub fn flush_expired(&mut self, now: Instant) -> Vec<(EncodedPacket, SocksAddr)> {
        let mut out = Vec::new();
        for (addr, state) in &mut self.addrs {
            if state.deadline.is_some_and(|deadline| deadline <= now)
                && !state.coded_sources.is_empty()
            {
                for bytes in state.flush_block(&self.codebook) {
                    out.push((
                        EncodedPacket {
                            bytes,
                            is_parity: true,
                        },
                        addr.clone(),
                    ));
                }
            }
        }
        out
    }

    pub fn flush_all(&mut self) -> Vec<(EncodedPacket, SocksAddr)> {
        let mut out = Vec::new();
        for (addr, state) in &mut self.addrs {
            if !state.coded_sources.is_empty() {
                for bytes in state.flush_block(&self.codebook) {
                    out.push((
                        EncodedPacket {
                            bytes,
                            is_parity: true,
                        },
                        addr.clone(),
                    ));
                }
            }
        }
        out
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.addrs.values().filter_map(|s| s.deadline).min()
    }

    #[cfg(test)]
    pub(crate) fn set_next_block_id(&mut self, addr: &SocksAddr, block_id: u64) {
        self.tick = self.tick.wrapping_add(1);
        let k = self.codebook.k();
        let tick = self.tick;
        let state = self
            .addrs
            .entry(addr.clone())
            .or_insert_with(|| AddrEncoderState::new(k, tick));
        state.next_block_id = block_id & MAX_BLOCK_ID;
    }

    fn prune_oldest_idle(&mut self) {
        if let Some(victim) = self
            .addrs
            .iter()
            .filter(|(_, state)| state.coded_sources.is_empty())
            .min_by_key(|(_, state)| state.last_used_tick)
            .map(|(addr, _)| addr.clone())
        {
            self.addrs.remove(&victim);
        }
    }
}

struct BlockDecoderState {
    k_eff: Option<u8>,
    /// Length of the coded parity slice `LEN (2B) | PARITY_PAYLOAD` (`>= 2`).
    parity_coded_len: Option<usize>,
    /// Contiguous `[LEN (2B) | PAYLOAD]` slices (`pkt[FEC_META_LEN..]`).
    sources: Vec<Option<Bytes>>,
    source_count: usize,
    /// Contiguous `[ENCODED_LEN (2B) | PARITY_PAYLOAD]` slices (`pkt[FEC_META_LEN..]`).
    parities: Vec<Option<Bytes>>,
    parity_count: usize,
}

impl BlockDecoderState {
    fn new(n: u8, k: u8) -> Self {
        Self {
            k_eff: None,
            parity_coded_len: None,
            sources: vec![None; k as usize],
            source_count: 0,
            parities: vec![None; (n - k) as usize],
            parity_count: 0,
        }
    }
}

fn recover_missing(
    codebook: &ReedSolomonCodebook,
    block: &BlockDecoderState,
) -> Result<Vec<Bytes>, SError> {
    let k_eff = block.k_eff.ok_or(SError::ProtocolViolation)? as usize;
    let shard_len = block.parity_coded_len.ok_or(SError::ProtocolViolation)?;
    if shard_len < 2 {
        return Err(SError::ProtocolViolation);
    }
    let max_len = shard_len - 2;

    let mut missing_cols = Vec::new();
    for (idx, slot) in block.sources[..k_eff].iter().enumerate() {
        if slot.is_none() {
            missing_cols.push(idx);
        }
    }
    let r = missing_cols.len();
    if r == 0 {
        return Ok(Vec::new());
    }

    let mut parity_rows = Vec::with_capacity(r);
    let mut syndromes: Vec<Vec<u8>> = Vec::with_capacity(r);
    for (p_row, slot) in block.parities.iter().enumerate() {
        if let Some(parity_coded) = slot {
            if parity_coded.len() != shard_len {
                return Err(SError::ProtocolViolation);
            }
            let mut y = parity_coded.to_vec();
            for (src_idx, src_opt) in block.sources[..k_eff].iter().enumerate() {
                if let Some(src_coded) = src_opt {
                    if src_coded.len() > shard_len {
                        return Err(SError::ProtocolViolation);
                    }
                    let coeff = codebook.parity_coeff(p_row, src_idx);
                    mul_add_slice(&mut y[..src_coded.len()], src_coded, coeff);
                }
            }
            parity_rows.push(p_row);
            syndromes.push(y);
            if parity_rows.len() == r {
                break;
            }
        }
    }

    if parity_rows.len() < r {
        return Err(SError::ProtocolViolation);
    }

    let inv = codebook.invert_submatrix(&parity_rows, &missing_cols)?;
    let mut recovered = Vec::with_capacity(r);
    for row in 0..r {
        let mut shard = BytesMut::zeroed(shard_len);
        mul_slice(&mut shard, &syndromes[0], inv[row * r]);
        for (col, syndrome) in syndromes.iter().enumerate().skip(1) {
            mul_add_slice(&mut shard, syndrome, inv[row * r + col]);
        }

        let pkt_len = u16::from_be_bytes([shard[0], shard[1]]) as usize;
        if pkt_len > max_len || shard[2 + pkt_len..].iter().any(|&b| b != 0) {
            return Err(SError::ProtocolViolation);
        }
        let mut payload = shard.split_off(2);
        payload.truncate(pkt_len);
        recovered.push(payload.freeze());
    }

    Ok(recovered)
}

struct AddrDecoderState {
    initialized: bool,
    highest_block_id: u64,
    completed_mask: u128,
    active_blocks: HashMap<u64, BlockDecoderState>,
    last_used_tick: u64,
}

impl AddrDecoderState {
    fn new(tick: u64) -> Self {
        Self {
            initialized: false,
            highest_block_id: 0,
            completed_mask: 0,
            active_blocks: HashMap::new(),
            last_used_tick: tick,
        }
    }

    #[inline]
    fn block_age(&self, block_id: u64) -> u64 {
        self.highest_block_id.wrapping_sub(block_id) & MAX_BLOCK_ID
    }

    fn on_packet(&mut self, codebook: &ReedSolomonCodebook, pkt: Bytes) -> DecodeOutput {
        if pkt.len() < FEC_HEADER_LEN {
            debug!(
                event = "fec:invalid_packet_dropped",
                len = pkt.len(),
                "dropping truncated FEC packet"
            );
            return DecodeOutput::default();
        }

        let byte0 = pkt[0];
        let symbol_id = pkt[1];
        if symbol_id >= codebook.n() {
            debug!(
                event = "fec:invalid_packet_dropped",
                symbol_id,
                n = codebook.n(),
                "dropping FEC packet with out-of-range symbol_id"
            );
            return DecodeOutput::default();
        }

        let block_id = decode_u40_be(&pkt[2..FEC_META_LEN]);
        let len_bytes = [pkt[FEC_META_LEN], pkt[FEC_META_LEN + 1]];
        let coded = pkt.slice(FEC_META_LEN..);
        let body = pkt.slice(FEC_HEADER_LEN..);
        let is_source = symbol_id < codebook.k();

        if is_source {
            if byte0 != 0 {
                debug!(
                    event = "fec:invalid_packet_dropped",
                    reserved = byte0,
                    "dropping source FEC packet with non-zero reserved byte"
                );
                return DecodeOutput::default();
            }
            let declared_len = u16::from_be_bytes(len_bytes) as usize;
            if body.len() != declared_len {
                debug!(
                    event = "fec:invalid_packet_dropped",
                    declared_len,
                    actual_len = body.len(),
                    "dropping source FEC packet with mismatched length"
                );
                return DecodeOutput::default();
            }
        } else {
            let k_eff = byte0;
            if k_eff == 0 || k_eff > codebook.k() {
                debug!(
                    event = "fec:invalid_packet_dropped",
                    k_eff,
                    k = codebook.k(),
                    "dropping parity FEC packet with invalid k_eff"
                );
                return DecodeOutput::default();
            }
        }

        if !self.initialized {
            self.initialized = true;
            self.highest_block_id = block_id;
            self.completed_mask = 0;
        }

        let forward = block_id.wrapping_sub(self.highest_block_id) & MAX_BLOCK_ID;
        let age = if forward == 0 {
            0
        } else if forward < BLOCK_ID_HALF {
            if forward >= COMPLETED_WINDOW {
                self.completed_mask = 0;
            } else {
                self.completed_mask <<= forward;
            }
            self.highest_block_id = block_id;
            let highest = self.highest_block_id;
            self.active_blocks
                .retain(|&bid, _| (highest.wrapping_sub(bid) & MAX_BLOCK_ID) < COMPLETED_WINDOW);
            0
        } else {
            let age = self.block_age(block_id);
            if age >= COMPLETED_WINDOW {
                return DecodeOutput::default();
            }
            age
        };

        if (self.completed_mask & (1u128 << age)) != 0 {
            return DecodeOutput::default();
        }

        if !self.active_blocks.contains_key(&block_id)
            && self.active_blocks.len() >= MAX_ACTIVE_BLOCKS_PER_ADDR
        {
            let highest = self.highest_block_id;
            if let Some(&oldest_bid) = self
                .active_blocks
                .keys()
                .max_by_key(|&&bid| highest.wrapping_sub(bid) & MAX_BLOCK_ID)
            {
                self.active_blocks.remove(&oldest_bid);
            }
        }

        let n = codebook.n();
        let k = codebook.k();
        let block = self
            .active_blocks
            .entry(block_id)
            .or_insert_with(|| BlockDecoderState::new(n, k));

        if is_source {
            let idx = symbol_id as usize;
            if block.k_eff.is_some_and(|ke| symbol_id >= ke)
                || block.parity_coded_len.is_some_and(|pl| coded.len() > pl)
            {
                debug!(
                    event = "fec:invalid_packet_dropped",
                    block_id,
                    symbol_id,
                    "dropping source FEC packet inconsistent with block parity metadata"
                );
                return DecodeOutput::default();
            }
            if block.sources[idx].is_some() {
                return DecodeOutput::default();
            }

            block.sources[idx] = Some(coded);
            block.source_count += 1;
            let mut out = DecodeOutput {
                packets: vec![body],
                source_received: 1,
                source_recovered: 0,
            };

            let target_k = block.k_eff.unwrap_or(k) as usize;
            if block.source_count == target_k {
                self.completed_mask |= 1u128 << age;
                self.active_blocks.remove(&block_id);
                return out;
            }

            if let Some(k_eff) = block.k_eff
                && block.source_count + block.parity_count >= k_eff as usize
            {
                match recover_missing(codebook, block) {
                    Ok(recovered) => {
                        out.source_recovered = recovered.len() as u64;
                        out.packets.extend(recovered);
                        self.completed_mask |= 1u128 << age;
                    }
                    Err(_) => {
                        debug!(
                            event = "fec:block_recovery_failed",
                            block_id, "dropping inconsistent FEC block during recovery"
                        );
                    }
                }
                self.active_blocks.remove(&block_id);
            }
            out
        } else {
            let k_eff = byte0;
            let p_idx = (symbol_id - k) as usize;
            if block.k_eff.is_some_and(|existing| existing != k_eff)
                || block
                    .parity_coded_len
                    .is_some_and(|existing| existing != coded.len())
                || block.sources[k_eff as usize..].iter().any(Option::is_some)
                || block.sources[..k_eff as usize]
                    .iter()
                    .flatten()
                    .any(|s| s.len() > coded.len())
            {
                debug!(
                    event = "fec:invalid_packet_dropped",
                    block_id,
                    symbol_id,
                    k_eff,
                    "dropping parity FEC packet inconsistent with block state"
                );
                return DecodeOutput::default();
            }
            if block.parities[p_idx].is_some() {
                return DecodeOutput::default();
            }

            block.k_eff = Some(k_eff);
            block.parity_coded_len = Some(coded.len());

            if block.source_count == k_eff as usize {
                self.completed_mask |= 1u128 << age;
                self.active_blocks.remove(&block_id);
                return DecodeOutput::default();
            }

            block.parities[p_idx] = Some(coded);
            block.parity_count += 1;

            if block.source_count + block.parity_count >= k_eff as usize {
                let out = match recover_missing(codebook, block) {
                    Ok(recovered) => {
                        self.completed_mask |= 1u128 << age;
                        let count = recovered.len() as u64;
                        DecodeOutput {
                            packets: recovered,
                            source_received: 0,
                            source_recovered: count,
                        }
                    }
                    Err(_) => {
                        debug!(
                            event = "fec:block_recovery_failed",
                            block_id, "dropping inconsistent FEC block during recovery"
                        );
                        DecodeOutput::default()
                    }
                };
                self.active_blocks.remove(&block_id);
                return out;
            }
            DecodeOutput::default()
        }
    }
}

/// Per-`SocksAddr` systematic FEC decoder.
pub(crate) struct MultiAddrFecDecoder {
    codebook: Arc<ReedSolomonCodebook>,
    addrs: HashMap<SocksAddr, AddrDecoderState>,
    tick: u64,
}

impl MultiAddrFecDecoder {
    pub fn new(codebook: Arc<ReedSolomonCodebook>) -> Self {
        Self {
            codebook,
            addrs: HashMap::new(),
            tick: 0,
        }
    }

    pub fn decode(&mut self, pkt: Bytes, addr: &SocksAddr) -> DecodeOutput {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if !self.addrs.contains_key(addr)
            && self.addrs.len() >= MAX_TRACKED_ADDRS
            && let Some(victim) = self
                .addrs
                .iter()
                .min_by_key(|(_, state)| state.last_used_tick)
                .map(|(k, _)| k.clone())
        {
            self.addrs.remove(&victim);
        }
        let state = self
            .addrs
            .entry(addr.clone())
            .or_insert_with(|| AddrDecoderState::new(tick));
        state.last_used_tick = tick;
        state.on_packet(&self.codebook, pkt)
    }
}
