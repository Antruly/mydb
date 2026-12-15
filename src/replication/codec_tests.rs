//! Exercise the actual receiver codec, including the 24-bit packet boundary.
use bytes::BytesMut;
use mysql_common::proto::codec::{Compression, PacketCodec};

fn codec(zstd: bool) -> PacketCodec {
    let mut c = PacketCodec::default();
    c.max_allowed_packet = 32 * 1024 * 1024;
    if zstd {
        c.compress_zstd(3);
    } else {
        c.compress(Compression::fast());
    }
    c
}

#[test]
fn compressed_replication_decodes_fragmented_and_raw_frames() {
    for zstd in [false, true] {
        let mut sender = codec(zstd);
        let mut receiver = codec(zstd);
        for size in [1, 256, 65537, 0xff_ffff, 0x100_0123] {
            let bytes = vec![0x5a; size];
            let mut encoded = BytesMut::new();
            sender.encode(&mut bytes.as_slice(), &mut encoded).unwrap();
            let mut frame = BytesMut::new();
            let mut decoded = Vec::new();
            let mut complete = false;
            for chunk in encoded.chunks(41) {
                assert!(!complete);
                frame.extend_from_slice(chunk);
                complete = receiver.decode(&mut frame, &mut decoded).unwrap();
            }
            assert!(complete && frame.is_empty());
            assert_eq!(decoded.len(), bytes.len());
            assert!(decoded == bytes);
        }
    }
}

#[test]
fn compressed_replication_rejects_inconsistent_plain_lengths() {
    for zstd in [false, true] {
        let bytes = vec![b'z'; 4096];
        let mut encoded = BytesMut::new();
        codec(zstd)
            .encode(&mut bytes.as_slice(), &mut encoded)
            .unwrap();
        for len in [4099u32, 4101] {
            let mut copy = encoded.clone();
            copy[4..7].copy_from_slice(&len.to_le_bytes()[..3]);
            assert!(codec(zstd).decode(&mut copy, &mut Vec::new()).is_err());
        }
        let mut limited = codec(zstd);
        limited.max_allowed_packet = 1024;
        assert!(limited.decode(&mut encoded, &mut Vec::new()).is_err());
    }
}
