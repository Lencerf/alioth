// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::mem::offset_of;
use std::os::unix::fs::FileExt;
use std::path::Path;

use assert_matches::assert_matches;
use miniz_oxide::deflate;
use rstest::rstest;
use tempfile::TempDir;
use zerocopy::{FromZeros, IntoBytes};

use crate::blk::Error;
use crate::blk::qcow2::cache::TableCache;
use crate::blk::qcow2::{
    QCOW2_MAGIC, QCOW2_OFLAG_COMPRESSED, QCOW2_OFLAG_COPIED, QCOW2_V2_HDR_SIZE,
    QCOW2_V3_MIN_HDR_SIZE, Qcow2, Qcow2CmprDesc, Qcow2Compression, Qcow2ExtHdr, Qcow2ExtType,
    Qcow2Hdr, Qcow2IncompatibleFeatures, Qcow2L1, Qcow2StdDesc,
};
use crate::utils::endian::Bu64;

/// Creates a spec-compliant empty QCOW2 image (v2 or v3) with:
/// - cluster 0: header (plus optional backing file extension & name)
/// - cluster 1: refcount table
/// - cluster 2: refcount block 0 (clusters 0..4 marked refcount=1)
/// - cluster 3: L1 table (zeroed)
fn create_empty_qcow2(
    path: &Path,
    version: u32,
    cluster_bits: u32,
    refcount_order: u32,
    virtual_size: u64,
    backing: Option<(&str, Option<&str>)>,
) {
    let cluster_size = 1u64 << cluster_bits;
    let l2_entries = cluster_size / 8;
    let l1_size = virtual_size.div_ceil(cluster_size).div_ceil(l2_entries) as u32;

    let rt_offset = cluster_size;
    let rb0_offset = 2 * cluster_size;
    let l1_offset = if l1_size > 0 { 3 * cluster_size } else { 0 };

    let mut hdr = Qcow2Hdr::new_zeroed();
    hdr.magic = QCOW2_MAGIC;
    hdr.version = version.into();
    hdr.cluster_bits = cluster_bits.into();
    hdr.size = virtual_size.into();
    hdr.l1_size = l1_size.into();
    hdr.l1_table_offset = l1_offset.into();
    hdr.refcount_table_offset = rt_offset.into();
    hdr.refcount_table_clusters = 1.into();
    if version >= 3 {
        hdr.refcount_order = refcount_order.into();
        hdr.header_length = (size_of::<Qcow2Hdr>() as u32).into();
        hdr.compression_type = Qcow2Compression::DEFLATE;
    }

    let hdr_len = if version == 2 {
        QCOW2_V2_HDR_SIZE
    } else {
        size_of::<Qcow2Hdr>()
    };

    let f = File::create(path).unwrap();
    let mut pos = hdr_len as u64;
    if let Some((backing_name, backing_fmt)) = backing {
        if let Some(fmt) = backing_fmt {
            let ext = Qcow2ExtHdr {
                magic: Qcow2ExtType::BACKING_FILE_FORMAT.raw().into(),
                length: (fmt.len() as u32).into(),
            };
            f.write_all_at(ext.as_bytes(), pos).unwrap();
            pos += size_of::<Qcow2ExtHdr>() as u64;
            f.write_all_at(fmt.as_bytes(), pos).unwrap();
            pos += (fmt.len() as u64).next_multiple_of(8);
        }
        let end_ext = Qcow2ExtHdr {
            magic: Qcow2ExtType::END.raw().into(),
            length: 0.into(),
        };
        f.write_all_at(end_ext.as_bytes(), pos).unwrap();
        pos += size_of::<Qcow2ExtHdr>() as u64;

        hdr.backing_file_offset = pos.into();
        hdr.backing_file_size = (backing_name.len() as u32).into();
        f.write_all_at(backing_name.as_bytes(), pos).unwrap();
    }

    f.write_all_at(&hdr.as_bytes()[..hdr_len], 0).unwrap();

    // Refcount table entry 0 -> cluster 2 (refcount block 0).
    let rt0 = Bu64::from(rb0_offset);
    f.write_all_at(rt0.as_bytes(), rt_offset).unwrap();

    let rb0 = vec![0u8; cluster_size as usize];
    f.write_all_at(&rb0, rb0_offset).unwrap();

    if l1_size > 0 {
        f.write_all_at(&vec![0u8; l1_size as usize * 8], l1_offset)
            .unwrap();
    }
}

#[rstest]
#[case(Qcow2L1(0xfe002cd | (1 << 63)), 0xfe00200)]
#[case(Qcow2L1(0xfe003ff | (1 << 63)), 0xfe00200)]
fn test_l1entry_l2_offset(#[case] entry: Qcow2L1, #[case] offset: u64) {
    assert_eq!(entry.l2_offset(), offset)
}

#[rstest]
#[case(Qcow2StdDesc(0xfe00201), 0xfe00200)]
#[case(Qcow2StdDesc(0xfe003ff), 0xfe00200)]
fn test_std_desc_cluster_offset(#[case] desc: Qcow2StdDesc, #[case] offset: u64) {
    assert_eq!(desc.cluster_offset(), offset)
}

#[rstest]
#[case(Qcow2CmprDesc(0x100210), 0x100210, 0x1f0)]
#[case(Qcow2CmprDesc(0x100200 | (1 << 54)), 0x100200, 0x400)]
fn test_cmpr_desc_offset_size(#[case] desc: Qcow2CmprDesc, #[case] offset: u64, #[case] size: u64) {
    assert_eq!(desc.offset_size(16), (offset, size))
}

#[test]
fn test_table_cache_lru_eviction() {
    let mut cache = TableCache::new(2);
    cache.insert(10, "a");
    cache.insert(20, "b");
    // Touch key 10 so key 20 becomes LRU.
    assert_eq!(cache.get_mut(10), Some(&mut "a"));
    cache.insert(30, "c");
    assert_eq!(cache.get_mut(20), None);
    assert_eq!(cache.get_mut(10), Some(&mut "a"));
    assert_eq!(cache.get_mut(30), Some(&mut "c"));
}

#[test]
fn test_header_validation_errors() {
    let dir = TempDir::new().unwrap();

    // Bad magic.
    let bad_magic = dir.path().join("bad_magic.qcow2");
    let mut hdr = Qcow2Hdr::new_zeroed();
    hdr.magic = *b"NOPE";
    fs::write(&bad_magic, hdr.as_bytes()).unwrap();
    assert_matches!(
        Qcow2::open(&bad_magic, true),
        Err(Error::InvalidMagic { .. })
    );

    // Unsupported version.
    let bad_ver = dir.path().join("bad_ver.qcow2");
    create_empty_qcow2(&bad_ver, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&bad_ver)
        .unwrap()
        .write_all_at(&4u32.to_be_bytes(), offset_of!(Qcow2Hdr, version) as u64)
        .unwrap();
    assert_matches!(
        Qcow2::open(&bad_ver, true),
        Err(Error::UnsupportedVersion { version: 4, .. })
    );

    // Invalid cluster_bits.
    let bad_cbits = dir.path().join("bad_cbits.qcow2");
    create_empty_qcow2(&bad_cbits, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&bad_cbits)
        .unwrap()
        .write_all_at(
            &22u32.to_be_bytes(),
            offset_of!(Qcow2Hdr, cluster_bits) as u64,
        )
        .unwrap();
    assert_matches!(
        Qcow2::open(&bad_cbits, true),
        Err(Error::InvalidClusterBits { bits: 22, .. })
    );

    // Encrypted image.
    let encrypted = dir.path().join("encrypted.qcow2");
    create_empty_qcow2(&encrypted, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&encrypted)
        .unwrap()
        .write_all_at(
            &2u32.to_be_bytes(),
            offset_of!(Qcow2Hdr, crypt_method) as u64,
        )
        .unwrap();
    assert_matches!(
        Qcow2::open(&encrypted, true),
        Err(Error::UnsupportedEncryption { method: 2, .. })
    );

    // Invalid v3 header_length (not multiple of 8).
    let bad_hlen = dir.path().join("bad_hlen.qcow2");
    create_empty_qcow2(&bad_hlen, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&bad_hlen)
        .unwrap()
        .write_all_at(
            &((QCOW2_V3_MIN_HDR_SIZE as u32) + 4).to_be_bytes(),
            offset_of!(Qcow2Hdr, header_length) as u64,
        )
        .unwrap();
    assert_matches!(
        Qcow2::open(&bad_hlen, true),
        Err(Error::InvalidHeaderLength { length: 108, .. })
    );

    // Incompatible features: CORRUPT rejected even readonly; DIRTY allowed readonly but rejected rw.
    let dirty = dir.path().join("dirty.qcow2");
    create_empty_qcow2(&dirty, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&dirty)
        .unwrap()
        .write_all_at(
            &Qcow2IncompatibleFeatures::DIRTY.bits().to_be_bytes(),
            offset_of!(Qcow2Hdr, incompatible_features) as u64,
        )
        .unwrap();
    assert!(Qcow2::open(&dirty, true).is_ok());
    assert_matches!(
        Qcow2::open(&dirty, false),
        Err(Error::UnsupportedFeatures { features, .. })
            if features == Qcow2IncompatibleFeatures::DIRTY
    );

    let ext_l2 = dir.path().join("ext_l2.qcow2");
    create_empty_qcow2(&ext_l2, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&ext_l2)
        .unwrap()
        .write_all_at(
            &Qcow2IncompatibleFeatures::EXTERNAL_L2.bits().to_be_bytes(),
            offset_of!(Qcow2Hdr, incompatible_features) as u64,
        )
        .unwrap();
    assert_matches!(
        Qcow2::open(&ext_l2, true),
        Err(Error::UnsupportedFeatures { features, .. })
            if features == Qcow2IncompatibleFeatures::EXTERNAL_L2
    );

    // Non-DEFLATE compression_type without incompatible bit still rejected.
    let zstd = dir.path().join("zstd.qcow2");
    create_empty_qcow2(&zstd, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&zstd)
        .unwrap()
        .write_all_at(
            &[Qcow2Compression::ZSTD.raw()],
            offset_of!(Qcow2Hdr, compression_type) as u64,
        )
        .unwrap();
    assert_matches!(
        Qcow2::open(&zstd, true),
        Err(Error::UnsupportedCompression { compression, .. })
            if compression == Qcow2Compression::ZSTD
    );

    // Invalid refcount_order.
    let bad_rc = dir.path().join("bad_rc.qcow2");
    create_empty_qcow2(&bad_rc, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&bad_rc)
        .unwrap()
        .write_all_at(
            &7u32.to_be_bytes(),
            offset_of!(Qcow2Hdr, refcount_order) as u64,
        )
        .unwrap();
    assert_matches!(
        Qcow2::open(&bad_rc, true),
        Err(Error::InvalidRefcountOrder { order: 7, .. })
    );

    // Snapshots allowed readonly, rejected rw.
    let snaps = dir.path().join("snaps.qcow2");
    create_empty_qcow2(&snaps, 3, 16, 4, 65536, None);
    File::options()
        .write(true)
        .open(&snaps)
        .unwrap()
        .write_all_at(
            &1u32.to_be_bytes(),
            offset_of!(Qcow2Hdr, nb_snapshots) as u64,
        )
        .unwrap();
    assert!(Qcow2::open(&snaps, true).is_ok());
    assert_matches!(
        Qcow2::open(&snaps, false),
        Err(Error::SnapshotsNotSupported { .. })
    );

    // Autoclear features preserved on ro open and cleared on rw open.
    let autoclear = dir.path().join("autoclear.qcow2");
    create_empty_qcow2(&autoclear, 3, 16, 4, 65536, None);
    let ac_off = offset_of!(Qcow2Hdr, autoclear_features) as u64;
    File::options()
        .write(true)
        .open(&autoclear)
        .unwrap()
        .write_all_at(&0xdead_beefu64.to_be_bytes(), ac_off)
        .unwrap();
    {
        let _ro = Qcow2::open(&autoclear, true).unwrap();
    }
    let mut ac_bytes = [0u8; 8];
    File::open(&autoclear)
        .unwrap()
        .read_exact_at(&mut ac_bytes, ac_off)
        .unwrap();
    assert_eq!(u64::from_be_bytes(ac_bytes), 0xdead_beef);
    {
        let _rw = Qcow2::open(&autoclear, false).unwrap();
    }
    File::open(&autoclear)
        .unwrap()
        .read_exact_at(&mut ac_bytes, ac_off)
        .unwrap();
    assert_eq!(u64::from_be_bytes(ac_bytes), 0);

    // Unsupported backing format extension.
    let bad_backing_fmt = dir.path().join("bad_backing_fmt.qcow2");
    let dummy_base = dir.path().join("base.vmdk");
    fs::write(&dummy_base, [0u8; 512]).unwrap();
    create_empty_qcow2(
        &bad_backing_fmt,
        3,
        16,
        4,
        65536,
        Some(("base.vmdk", Some("vmdk"))),
    );
    assert_matches!(
        Qcow2::open(&bad_backing_fmt, true),
        Err(Error::UnsupportedBackingFormat { format, .. }) if format == "vmdk"
    );

    // Cyclic backing file chain hits depth limit.
    let cyc_a = dir.path().join("cyc_a.qcow2");
    let cyc_b = dir.path().join("cyc_b.qcow2");
    create_empty_qcow2(
        &cyc_a,
        3,
        16,
        4,
        65536,
        Some(("cyc_b.qcow2", Some("qcow2"))),
    );
    create_empty_qcow2(
        &cyc_b,
        3,
        16,
        4,
        65536,
        Some(("cyc_a.qcow2", Some("qcow2"))),
    );
    assert_matches!(
        Qcow2::open(&cyc_a, true),
        Err(Error::BackingDepthExceeded { .. })
    );
}

#[test]
fn test_compressed_cluster_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("compressed.qcow2");
    let cluster_bits = 12; // 4 KiB
    let cluster_size = 1u64 << cluster_bits;
    let virtual_size = cluster_size * 4;
    create_empty_qcow2(&path, 3, cluster_bits, 4, virtual_size, None);

    // Craft a compressed cluster at an unaligned offset inside cluster 5 (0x5123),
    // with L2 table at cluster 4 (0x4000).
    let l2_offset = 4 * cluster_size;
    let cmpr_offset = 5 * cluster_size + 0x123;
    let original_cluster: Vec<u8> = (0..cluster_size as usize)
        .map(|i| if i < 2048 { 0x41 } else { (i % 13) as u8 })
        .collect();
    let compressed = deflate::compress_to_vec(&original_cluster, 6);
    assert!(compressed.len() < cluster_size as usize);

    let end_off = cmpr_offset + compressed.len() as u64;
    let start_sector = cmpr_offset / 512;
    let end_sector = (end_off - 1) / 512;
    let extra_sectors = end_sector - start_sector;
    let size_bits = cluster_bits - 8;
    let offset_bits = 62 - size_bits;
    let l2_val = QCOW2_OFLAG_COMPRESSED | (extra_sectors << offset_bits) | cmpr_offset;

    {
        let f = File::options().read(true).write(true).open(&path).unwrap();
        f.write_all_at(
            Bu64::from(l2_offset | QCOW2_OFLAG_COPIED).as_bytes(),
            3 * cluster_size,
        )
        .unwrap();
        f.write_all_at(Bu64::from(l2_val).as_bytes(), l2_offset + 8)
            .unwrap();
        f.write_all_at(&compressed, cmpr_offset).unwrap();
    }

    let mut img = Qcow2::open(&path, true).unwrap();
    assert!(
        img.map_single_cluster(cluster_size, 512, false)
            .unwrap()
            .is_none()
    );

    let mut read_buf = vec![0u8; cluster_size as usize];
    img.read_at(&mut read_buf, cluster_size).unwrap();
    assert_eq!(read_buf, original_cluster);
}

#[test]
fn test_zero_clusters_and_backing_read() {
    let dir = TempDir::new().unwrap();
    let cluster_bits = 12; // 4 KiB
    let cluster_size = 1u64 << cluster_bits;

    let base_raw = dir.path().join("base.raw");
    let mut base_bytes = vec![0x11u8; cluster_size as usize];
    base_bytes.extend_from_slice(&vec![0x22u8; cluster_size as usize]);
    fs::write(&base_raw, &base_bytes).unwrap();

    let top_path = dir.path().join("top.qcow2");
    create_empty_qcow2(
        &top_path,
        3,
        cluster_bits,
        4,
        cluster_size * 4,
        Some(("base.raw", Some("raw"))),
    );

    {
        let f = File::options()
            .read(true)
            .write(true)
            .open(&top_path)
            .unwrap();
        let l2_off = 4 * cluster_size;
        let prealloc_off = 5 * cluster_size;
        f.write_all_at(
            Bu64::from(l2_off | QCOW2_OFLAG_COPIED).as_bytes(),
            3 * cluster_size,
        )
        .unwrap();
        // L2[0]: plain zero cluster masks base.raw.
        f.write_all_at(Bu64::from(1u64).as_bytes(), l2_off).unwrap();
        // L2[2]: preallocated zero cluster masks stale host bytes.
        f.write_all_at(
            Bu64::from(prealloc_off | QCOW2_OFLAG_COPIED | 1).as_bytes(),
            l2_off + 16,
        )
        .unwrap();
        f.write_all_at(&vec![0xffu8; cluster_size as usize], prealloc_off)
            .unwrap();
    }

    let mut top = Qcow2::open(&top_path, true).unwrap();
    let mut buf = vec![0xaau8; (cluster_size * 4) as usize];
    top.read_at(&mut buf, 0).unwrap();

    assert!(buf[..cluster_size as usize].iter().all(|&b| b == 0));
    assert!(
        buf[cluster_size as usize..(2 * cluster_size) as usize]
            .iter()
            .all(|&b| b == 0x22)
    );
    assert!(
        buf[(2 * cluster_size) as usize..(3 * cluster_size) as usize]
            .iter()
            .all(|&b| b == 0)
    );
    assert!(buf[(3 * cluster_size) as usize..].iter().all(|&b| b == 0));
}

#[test]
fn test_unaligned_virtual_size_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("unaligned.qcow2");
    create_empty_qcow2(&path, 3, 12, 4, 461, None);

    let mut img = Qcow2::open(&path, true).unwrap();
    assert_eq!(img.size(), 461);

    let mut read_buf = [0x5au8; 512];
    img.read_at(&mut read_buf, 0).unwrap();
    assert!(read_buf.iter().all(|&b| b == 0));

    let mut big = [0u8; 1024];
    assert_eq!(
        img.read_at(&mut big, 0).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}
