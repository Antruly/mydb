//! Each relay transaction can be read independently. Only control operations
//! use JSON. Consecutive row frames can share their decoding metadata.
use super::{io_error, QueryError, RelayOp, RelayRecord};
use crate::engine::executor::mem_budget::{ControlledMemoryCategory, ControlledMemoryCharge};
use crate::storage::format_versions::MYSQL_RELAY_VERSION;
use std::io::{Read, Write};

#[cfg(test)]
thread_local! {
    pub(super) static DENY_FRAME_AT:std::cell::Cell<Option<u64>>=const{std::cell::Cell::new(None)};
}

const MAGIC: &[u8; 4] = b"WBRL";
const HEADER: usize = 48;
const CONTROL: u8 = 0;
const ROW: u8 = 1;
const COMMIT: u8 = 2;
const REUSE: u8 = 3;
const MAX_CONTEXT: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Context(Option<RowContext>);

struct RowContext {
    fields: [Vec<u8>; 5],
    tag: [u8; 4],
    bytes: usize,
    _memory: ControlledMemoryCharge,
}

impl Context {
    fn remember(&mut self, fields: [&[u8]; 5], tag: [u8; 4]) -> Result<(), QueryError> {
        self.0 = None;
        let bytes = fields.iter().map(|f| f.len()).sum::<usize>();
        if bytes <= MAX_CONTEXT {
            let mut charge = memory()?;
            charge.try_grow_recoverable(bytes)?;
            self.0 = Some(RowContext {
                fields: fields.map(<[u8]>::to_vec),
                tag,
                bytes,
                _memory: charge,
            });
        }
        Ok(())
    }
}

pub(super) type Writer = (std::io::BufWriter<std::fs::File>, Context);

#[cfg(test)]
pub(super) fn write(
    writer: impl Write,
    record: &RelayRecord<&str, &RelayOp>,
) -> Result<(), QueryError> {
    Context::default().write(writer, record)
}

#[cfg(test)]
pub(super) fn read(
    reader: impl Read,
    remaining: u64,
    charge: &mut ControlledMemoryCharge,
) -> Result<Option<(RelayRecord, u64)>, QueryError> {
    Context::default().read(reader, remaining, charge)
}

fn invalid(text: impl Into<String>) -> QueryError {
    crate::error::catalog::ER_GET_ERRNO.error(text)
}

pub(super) fn memory() -> Result<ControlledMemoryCharge, QueryError> {
    ControlledMemoryCharge::try_new(ControlledMemoryCategory::BinlogTransient, 0)
}

impl RelayRecord {
    #[cfg(test)]
    pub(super) fn as_ref(&self) -> RelayRecord<&str, &RelayOp> {
        RelayRecord {
            source_uuid: &self.source_uuid,
            source_file: &self.source_file,
            source_pos: self.source_pos,
            gtid: self.gtid.as_deref(),
            op: &self.op,
        }
    }

    pub(super) fn boundary(&self) -> bool {
        matches!(
            &self.op,
            RelayOp::Rotate
                | RelayOp::TxnCommit { .. }
                | RelayOp::XaPrepare { .. }
                | RelayOp::XaFinish { .. }
                | RelayOp::Ddl {
                    transactional: false,
                    ..
                }
        )
    }
}

impl Context {
    // Header CRC protects the lengths independently. A corrupt length must never
    // be mistaken for an incomplete append during recovery.
    pub(super) fn write(
        &mut self,
        mut writer: impl Write,
        record: &RelayRecord<&str, &RelayOp>,
    ) -> Result<(), QueryError> {
        let mut header = [0u8; HEADER];
        header[0..4].copy_from_slice(MAGIC);
        header[4..6].copy_from_slice(&MYSQL_RELAY_VERSION.to_le_bytes());
        header[8..16].copy_from_slice(&record.source_pos.to_le_bytes());
        let control;
        let mut commit = [0u8; 16];
        let mut parts: [&[u8]; 6] = [
            record.source_uuid.as_bytes(),
            record.source_file.as_bytes(),
            record.gtid.unwrap_or_default().as_bytes(),
            &[],
            &[],
            &[],
        ];
        match record.op {
            RelayOp::RawRows {
                event_type,
                fde,
                table_map,
                rows,
            } => {
                header[6] = ROW;
                header[7] = *event_type;
                parts[3] = fde;
                parts[4] = table_map;
                parts[5] = rows;
            }
            RelayOp::TxnCommit {
                event_count,
                commit_ts,
            } => {
                header[6] = COMMIT;
                commit[..8].copy_from_slice(&event_count.to_le_bytes());
                commit[8..].copy_from_slice(&commit_ts.to_le_bytes());
                parts[5] = &commit;
            }
            op => {
                header[6] = CONTROL;
                control = serde_json::to_vec(op)
                    .map_err(|err| invalid(format!("encode relay operation: {err}")))?;
                parts[5] = &control;
            }
        }
        // A reference is valid only for the immediately preceding row in this
        // transaction. Bind it to the previous header, including its payload CRC.
        let previous;
        if header[6] == ROW {
            if let Some(ctx) = self.0.as_ref().filter(|ctx| {
                ctx.fields
                    .iter()
                    .zip(&parts[..5])
                    .all(|(a, b)| a.as_slice() == *b)
            }) {
                previous = ctx.tag;
                header[6] = REUSE;
                parts[..5].fill(&[]);
                parts[0] = &previous;
            }
        } else {
            self.0 = None;
        }
        let mut checksum = crc32fast::Hasher::new();
        for (word, part) in header[16..40].chunks_exact_mut(4).zip(parts) {
            if part.len() > crate::binlog::MAX_REPLICATION_PACKET_BYTES {
                return Err(invalid("relay field exceeds replication packet limit"));
            }
            word.copy_from_slice(&(part.len() as u32).to_le_bytes());
            checksum.update(part);
        }
        header[40..44].copy_from_slice(&checksum.finalize().to_le_bytes());
        let header_crc = crc32fast::hash(&header[..44]);
        header[44..].copy_from_slice(&header_crc.to_le_bytes());
        for part in std::iter::once(header.as_slice()).chain(parts) {
            writer
                .write_all(part)
                .map_err(|e| io_error("write relay frame", e))?;
        }
        match header[6] {
            ROW => {
                // The optimization is optional on the writer. On memory pressure
                // the next frame carries its complete decoding metadata.
                let _ = self.remember(std::array::from_fn(|i| parts[i]), header_crc.to_le_bytes());
            }
            REUSE => self.0.as_mut().unwrap().tag = header_crc.to_le_bytes(),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        mut reader: impl Read,
        remaining: u64,
        charge: &mut ControlledMemoryCharge,
    ) -> Result<Option<(RelayRecord, u64)>, QueryError> {
        if remaining < HEADER as u64 {
            return Ok(None);
        }
        let mut header = [0u8; HEADER];
        reader
            .read_exact(&mut header)
            .map_err(|e| io_error("read relay header", e))?;
        if &header[..4] != MAGIC || header[4..6] != MYSQL_RELAY_VERSION.to_le_bytes() {
            return Err(invalid("unsupported relay log magic or version"));
        }
        if header[44..] != crc32fast::hash(&header[..44]).to_le_bytes() {
            return Err(invalid("relay header checksum mismatch"));
        }
        let kind = header[6];
        let event_type = header[7];
        let mut lengths = [0usize; 6];
        let mut size = HEADER as u64;
        for (word, len) in header[16..40].chunks_exact(4).zip(&mut lengths) {
            *len = u32::from_le_bytes(word.try_into().unwrap()) as usize;
            if *len > crate::binlog::MAX_REPLICATION_PACKET_BYTES {
                return Err(invalid("relay field exceeds replication packet limit"));
            }
            size += *len as u64;
        }
        if !matches!(kind, ROW | CONTROL | COMMIT | REUSE)
            || (kind == REUSE && lengths[..5] != [4, 0, 0, 0, 0])
            || (!matches!(kind, ROW | REUSE)
                && (event_type != 0 || lengths[3] != 0 || lengths[4] != 0))
            || (kind == COMMIT && lengths[5] != 16)
        {
            return Err(invalid("invalid relay frame layout"));
        }
        if size > remaining {
            return Ok(None);
        }
        // Reserve before allocating. Raw images move directly into the transaction.
        let extra = if kind == CONTROL {
            lengths[5].saturating_mul(2)
        } else {
            0
        };
        #[cfg(test)]
        let extra =
            if DENY_FRAME_AT.get() == Some(u64::from_le_bytes(header[8..16].try_into().unwrap())) {
                usize::MAX
            } else {
                extra
            };
        charge.try_grow(
            usize::try_from(size)
                .unwrap_or(usize::MAX)
                .saturating_add(extra)
                .saturating_add(2 * std::mem::size_of::<RelayRecord>()),
        )?;
        let mut parts: [Vec<u8>; 6] = Default::default();
        let mut checksum = crc32fast::Hasher::new();
        for (part, len) in parts.iter_mut().zip(lengths) {
            part.try_reserve_exact(len)
                .map_err(|_| invalid("unable to allocate relay frame"))?;
            part.resize(len, 0);
            reader
                .read_exact(part)
                .map_err(|e| io_error("read relay field", e))?;
            checksum.update(part);
        }
        if header[40..44] != checksum.finalize().to_le_bytes() {
            return Err(invalid("relay payload checksum mismatch"));
        }
        let tag = header[44..48].try_into().unwrap();
        match kind {
            ROW => self.remember(std::array::from_fn(|i| parts[i].as_slice()), tag)?,
            REUSE => {
                let ctx = self
                    .0
                    .as_mut()
                    .filter(|c| parts[0] == c.tag)
                    .ok_or_else(|| invalid("missing or mismatched relay row context"))?;
                charge.try_grow(ctx.bytes)?;
                parts[..5].clone_from_slice(&ctx.fields);
                ctx.tag = tag;
            }
            _ => self.0 = None,
        }
        let [uuid, file, gtid, fde, table_map, rows] = parts;
        let op = match kind {
            ROW | REUSE => RelayOp::RawRows {
                event_type,
                fde,
                table_map,
                rows,
            },
            COMMIT => RelayOp::TxnCommit {
                event_count: u64::from_le_bytes(rows[..8].try_into().unwrap()),
                commit_ts: u64::from_le_bytes(rows[8..].try_into().unwrap()),
            },
            _ => {
                let op: RelayOp = serde_json::from_slice(&rows)
                    .map_err(|e| invalid(format!("invalid relay control data: {e}")))?;
                if matches!(op, RelayOp::RawRows { .. } | RelayOp::TxnCommit { .. }) {
                    return Err(invalid("unexpected relay operation in control frame"));
                }
                op
            }
        };
        let text =
            |bytes| String::from_utf8(bytes).map_err(|_| invalid("invalid relay coordinate"));
        Ok(Some((
            RelayRecord {
                source_uuid: text(uuid)?,
                source_file: text(file)?,
                source_pos: u64::from_le_bytes(header[8..16].try_into().unwrap()),
                gtid: if gtid.is_empty() {
                    None
                } else {
                    Some(text(gtid)?)
                },
                op,
            },
            size,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binlog_relay_row_context_binds_previous_frame_and_ends_at_commit() {
        let op = RelayOp::RawRows {
            event_type: 30,
            fde: vec![4; 120],
            table_map: vec![1; 80],
            rows: vec![9; 12],
        };
        let commit = RelayOp::TxnCommit {
            event_count: 3,
            commit_ts: 1,
        };
        let mut ctx = Context::default();
        let mut encode = |pos, op: &RelayOp| {
            let mut data = Vec::new();
            ctx.write(
                &mut data,
                &RelayRecord {
                    source_uuid: "uuid",
                    source_file: "bin.1",
                    source_pos: pos,
                    gtid: Some("uuid:1"),
                    op,
                },
            )
            .unwrap();
            data
        };
        let a = encode(1, &op);
        let b = encode(2, &op);
        let c = encode(3, &op);
        let d = encode(4, &commit);
        let e = encode(5, &op);
        assert_eq!(
            [a[6], b[6], c[6], d[6], e[6]],
            [ROW, REUSE, REUSE, COMMIT, ROW]
        );
        assert!(b.len() + 190 < a.len());
        let mut reader = Context::default();
        let mut decode =
            |bytes: &[u8]| reader.read(bytes, bytes.len() as u64, &mut memory().unwrap());
        assert!(decode(&b).is_err());
        assert!(decode(&a).unwrap().is_some());
        assert!(decode(&c).is_err());
        let (r, n) = decode(&b).unwrap().unwrap();
        assert_eq!(n, b.len() as u64);
        assert_eq!(r.source_pos, 2);
        assert_eq!(r.gtid.as_deref(), Some("uuid:1"));
        assert_eq!(
            serde_json::to_value(&r.op).unwrap(),
            serde_json::to_value(&op).unwrap()
        );
        assert!(decode(&d).unwrap().is_some());
        assert!(decode(&c).is_err());
    }

    #[test]
    fn binlog_relay_frame_round_trip_torn_crc_and_version() {
        let op = RelayOp::RawRows {
            event_type: 30,
            fde: vec![1, 2],
            table_map: vec![3, 4],
            rows: (0..=255).cycle().take(262_144).collect(),
        };
        let record = RelayRecord {
            source_uuid: "test",
            source_file: "bin.000001",
            source_pos: 120,
            gtid: None,
            op: &op,
        };
        let mut bytes = Vec::new();
        write(&mut bytes, &record).unwrap();
        assert!(bytes.len() < 262_144 + 128);
        let parse = |data: &[u8]| read(data, data.len() as u64, &mut memory().unwrap());
        let (decoded, n) = parse(&bytes).unwrap().unwrap();
        assert_eq!(n, bytes.len() as u64);
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&record).unwrap()
        );
        for end in [0, HEADER - 1, HEADER, bytes.len() - 1] {
            assert!(parse(&bytes[..end]).unwrap().is_none())
        }
        for offset in [0, 4, 16, 40, 47, HEADER, bytes.len() - 1] {
            bytes[offset] ^= 1;
            assert!(parse(&bytes).is_err());
            bytes[offset] ^= 1;
        }
    }
}
