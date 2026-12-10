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
use std::io::{ErrorKind, IoSlice, IoSliceMut};
use std::mem::offset_of;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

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
    Qcow2Hdr, Qcow2IncompatibleFeatures, Qcow2L1, Qcow2StdDesc, refcount,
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
    let l1_clusters = (l1_size as u64 * 8).div_ceil(cluster_size);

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

    // Refcount block 0: header (0), refcount table (1), rb0 (2), L1 table (3..3+l1_clusters).
    let mut rb0 = vec![0u8; cluster_size as usize];
    let eff_order = if version == 2 { 4 } else { refcount_order };
    for c in 0..(3 + l1_clusters) {
        refcount::write_entry(&mut rb0, c as usize, eff_order, 1);
    }
    f.write_all_at(&rb0, rb0_offset).unwrap();

    if l1_size > 0 {
        f.write_all_at(&vec![0u8; l1_size as usize * 8], l1_offset)
            .unwrap();
    }
}

fn has_qemu_img() -> bool {
    Command::new("qemu-img")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_qemu_img(args: &[&str]) {
    let out = Command::new("qemu-img")
        .args(args)
        .output()
        .expect("failed to execute qemu-img");
    assert!(
        out.status.success(),
        "qemu-img {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn assert_qemu_img_check_clean(path: &Path) {
    let out = Command::new("qemu-img")
        .args(["check", "--output=json"])
        .arg(path)
        .output()
        .expect("failed to execute qemu-img check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "qemu-img check failed on {path:?}:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("\"check-errors\": 0")
            && !stdout.contains("\"corruptions\"")
            && !stdout.contains("\"leaks\""),
        "qemu-img check reported errors/leaks on {path:?}:\n{stdout}"
    );
}

fn assert_qemu_img_compare_equal(qcow2_path: &Path, raw_path: &Path) {
    let out = Command::new("qemu-img")
        .args(["compare", "-f", "qcow2", "-F", "raw"])
        .arg(qcow2_path)
        .arg(raw_path)
        .output()
        .expect("failed to execute qemu-img compare");
    assert!(
        out.status.success(),
        "qemu-img compare mismatch:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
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
fn test_table_cache_lru_eviction_and_writeback() {
    let mut cache = TableCache::new(2);
    let mut evicted = Vec::new();
    cache
        .insert_with_evict(10, "a", true, |k, v| {
            evicted.push((k, *v));
            Ok::<_, ()>(())
        })
        .unwrap();
    cache
        .insert_with_evict(20, "b", true, |k, v| {
            evicted.push((k, *v));
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(cache.dirty_count(), 2);

    // Touch key 10 so key 20 becomes LRU, then insert key 30 -> key 20 is evicted and flushed.
    assert_eq!(cache.get_mut(10), Some(&mut "a"));
    cache
        .insert_with_evict(30, "c", false, |k, v| {
            evicted.push((k, *v));
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(evicted, vec![(20, "b")]);
    assert_eq!(cache.dirty_count(), 1);
    assert_eq!(cache.get_mut(20), None);
    assert_eq!(cache.get_mut(10), Some(&mut "a"));
    assert_eq!(cache.get_mut(30), Some(&mut "c"));

    // Mark key 30 dirty and flush_dirty writes both dirty keys in sorted order.
    cache.mark_dirty(30);
    assert_eq!(cache.dirty_count(), 2);
    let mut flushed = Vec::new();
    cache
        .flush_dirty(|k, v| {
            flushed.push((k, *v));
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(flushed, vec![(10, "a"), (30, "c")]);
    assert_eq!(cache.dirty_count(), 0);
}

#[rstest]
#[case(0, &[0, 1, 0, 1, 1, 0, 1, 1, 0])]
#[case(1, &[0, 1, 2, 3, 1, 2, 0, 3])]
#[case(2, &[0, 1, 7, 15, 3, 12])]
#[case(3, &[0, 1, 42, 255])]
#[case(4, &[0, 1, 0x1234, 0xffff])]
#[case(5, &[0, 1, 0x1234_5678, u32::MAX as u64])]
#[case(6, &[0, 1, 0x0123_4567_89ab_cdef, u64::MAX])]
fn test_refcount_entry_roundtrip(#[case] order: u32, #[case] values: &[u64]) {
    let mut block = vec![0u8; 64];
    for (idx, &val) in values.iter().enumerate() {
        let (off, len) = refcount::write_entry(&mut block, idx, order, val);
        assert!(off + len <= block.len());
    }
    for (idx, &val) in values.iter().enumerate() {
        assert_eq!(refcount::read_entry(&block, idx, order), val);
    }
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

#[rstest]
#[case::v2_512(2, 9, 4)]
#[case::v3_512(3, 9, 4)]
#[case::v3_4k(3, 12, 4)]
#[case::v3_64k(3, 16, 4)]
#[case::v3_rc1(3, 12, 0)]
#[case::v3_rc2(3, 12, 1)]
#[case::v3_rc4(3, 12, 2)]
#[case::v3_rc8(3, 12, 3)]
#[case::v3_rc32(3, 12, 5)]
#[case::v3_rc64(3, 12, 6)]
fn test_sparse_write_partial_rmw_and_reopen(
    #[case] version: u32,
    #[case] cluster_bits: u32,
    #[case] refcount_order: u32,
) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("disk.qcow2");
    let cluster_size = 1u64 << cluster_bits;
    let virtual_size = cluster_size * 10;
    create_empty_qcow2(
        &path,
        version,
        cluster_bits,
        refcount_order,
        virtual_size,
        None,
    );

    let mut expected = vec![0u8; virtual_size as usize];
    {
        let mut img = Qcow2::open(&path, false).unwrap();
        assert_eq!(img.size(), virtual_size);

        // Unallocated reads return zeros.
        let mut buf = vec![0xaa; virtual_size as usize];
        img.read_at(&mut buf, 0).unwrap();
        assert_eq!(buf, expected);

        // Full-cluster write at cluster 1.
        let c1_data: Vec<u8> = (0..cluster_size as usize)
            .map(|i| (i * 3 + 7) as u8)
            .collect();
        img.write_at(&c1_data, cluster_size).unwrap();
        expected[cluster_size as usize..(2 * cluster_size) as usize].copy_from_slice(&c1_data);

        // Spanning write across clusters 3, 4, and 5 (starting mid-cluster 3).
        let span_off = 3 * cluster_size + 128;
        let span_len = (2 * cluster_size) as usize + 64;
        let span_data: Vec<u8> = (0..span_len).map(|i| ((i ^ 0x5a) & 0xff) as u8).collect();
        img.write_at(&span_data, span_off).unwrap();
        expected[span_off as usize..span_off as usize + span_len].copy_from_slice(&span_data);

        // Partial overwrite inside cluster 4 (already allocated -> in-place write).
        let patch_off = 4 * cluster_size + 32;
        let patch = [0xeeu8; 96];
        img.write_at(&patch, patch_off).unwrap();
        expected[patch_off as usize..patch_off as usize + patch.len()].copy_from_slice(&patch);

        // `map_contiguous_extent` succeeds for allocated cluster 4 and contiguous clusters 3..=4,
        // and returns None for unallocated cluster 0 or ranges touching unallocated cluster 2.
        assert!(img.map_contiguous_extent(0, 512, false).unwrap().is_none());
        assert!(
            img.map_contiguous_extent(4 * cluster_size, 512, true)
                .unwrap()
                .is_some()
        );
        assert!(
            img.map_contiguous_extent(4 * cluster_size - 256, 512, true)
                .unwrap()
                .is_some()
        );
        assert!(
            img.map_contiguous_extent(2 * cluster_size - 256, 512, false)
                .unwrap()
                .is_none()
        );

        img.flush().unwrap();
    }

    // Reopen readonly and verify full contents persisted.
    let mut img = Qcow2::open(&path, true).unwrap();
    let mut actual = vec![0u8; virtual_size as usize];
    img.read_at(&mut actual, 0).unwrap();
    assert_eq!(actual, expected);

    // Readonly rejects writes.
    assert_eq!(
        img.write_at(&[1u8; 512], 0).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
}

#[test]
fn test_compressed_cluster_read_and_cow_overwrite() {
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
        // L1[0] -> l2_offset | COPIED.
        f.write_all_at(
            Bu64::from(l2_offset | QCOW2_OFLAG_COPIED).as_bytes(),
            3 * cluster_size,
        )
        .unwrap();
        // L2[1] -> compressed cluster descriptor (guest cluster 1).
        f.write_all_at(Bu64::from(l2_val).as_bytes(), l2_offset + 8)
            .unwrap();
        // Write compressed payload.
        f.write_all_at(&compressed, cmpr_offset).unwrap();
        // Update refcounts in rb0 (cluster 2): cluster 4 (L2) = 1, clusters spanning compressed data = 1.
        let mut rb0 = vec![0u8; cluster_size as usize];
        f.read_exact_at(&mut rb0, 2 * cluster_size).unwrap();
        refcount::write_entry(&mut rb0, 4, 4, 1);
        let first_c = cmpr_offset >> cluster_bits;
        let last_c =
            (cmpr_offset + ((extra_sectors + 1) * 512 - (cmpr_offset & 511)) - 1) >> cluster_bits;
        for c in first_c..=last_c {
            refcount::write_entry(&mut rb0, c as usize, 4, 1);
        }
        f.write_all_at(&rb0, 2 * cluster_size).unwrap();
    }

    let mut img = Qcow2::open(&path, false).unwrap();
    // Compressed cluster must not take direct extent fast path.
    assert!(
        img.map_contiguous_extent(cluster_size, 512, false)
            .unwrap()
            .is_none()
    );

    // Read sub-range and full compressed cluster.
    let mut read_buf = vec![0u8; cluster_size as usize];
    img.read_at(&mut read_buf, cluster_size).unwrap();
    assert_eq!(read_buf, original_cluster);

    // Partial write triggers COW decompression + allocation + freeing old compressed cluster.
    let patch = [0x99u8; 512];
    img.write_at(&patch, cluster_size + 512).unwrap();
    let mut expected = original_cluster;
    expected[512..1024].copy_from_slice(&patch);

    img.read_at(&mut read_buf, cluster_size).unwrap();
    assert_eq!(read_buf, expected);

    // Now the cluster is standard allocated with rc1=1 -> direct extent fast path hits!
    assert!(
        img.map_contiguous_extent(cluster_size, 512, true)
            .unwrap()
            .is_some()
    );

    // Verify old compressed cluster refcount was decremented back to 0.
    let old_rc = img
        .refcounts
        .as_mut()
        .unwrap()
        .get_refcount(&img.inner.file, cmpr_offset >> cluster_bits)
        .unwrap();
    assert_eq!(old_rc, 0);
}

#[test]
fn test_zero_clusters_and_backing_chain() {
    let dir = TempDir::new().unwrap();
    let cluster_bits = 12; // 4 KiB
    let cluster_size = 1u64 << cluster_bits;

    // Base raw image (smaller than overlay: only 2 clusters).
    let base_raw = dir.path().join("base.raw");
    let mut base_bytes = vec![0x11u8; cluster_size as usize];
    base_bytes.extend_from_slice(&vec![0x22u8; cluster_size as usize]);
    fs::write(&base_raw, &base_bytes).unwrap();

    // Mid QCOW2 overlay (3 clusters) backed by base.raw.
    let mid_path = dir.path().join("mid.qcow2");
    create_empty_qcow2(
        &mid_path,
        3,
        cluster_bits,
        4,
        cluster_size * 3,
        Some(("base.raw", Some("raw"))),
    );
    {
        let mut mid = Qcow2::open(&mid_path, false).unwrap();
        // Overwrite first 512 bytes of cluster 1 in mid (COW from base.raw).
        mid.write_at(&[0x33u8; 512], cluster_size).unwrap();
        // Write cluster 2 (beyond base.raw).
        mid.write_at(&[0x44u8; 512], 2 * cluster_size).unwrap();
    }

    // Top QCOW2 overlay (4 clusters) backed by mid.qcow2.
    let top_path = dir.path().join("top.qcow2");
    create_empty_qcow2(
        &top_path,
        3,
        cluster_bits,
        4,
        cluster_size * 4,
        Some(("mid.qcow2", Some("qcow2"))),
    );

    // Manually set a plain zero cluster at cluster 0 and a preallocated zero cluster at cluster 2
    // (with non-zero stale host bytes!) in top.qcow2 to verify zero-bit semantics.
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
        // L2[0]: plain zero cluster (zero=1, offset=0) -> must mask base.raw's 0x11!
        f.write_all_at(Bu64::from(1u64).as_bytes(), l2_off).unwrap();
        // L2[2]: preallocated zero cluster (zero=1, offset=prealloc_off, rc1=1) -> must read 0s despite 0xff on disk!
        f.write_all_at(
            Bu64::from(prealloc_off | QCOW2_OFLAG_COPIED | 1).as_bytes(),
            l2_off + 16,
        )
        .unwrap();
        f.write_all_at(&vec![0xffu8; cluster_size as usize], prealloc_off)
            .unwrap();
        let mut rb0 = vec![0u8; cluster_size as usize];
        f.read_exact_at(&mut rb0, 2 * cluster_size).unwrap();
        refcount::write_entry(&mut rb0, 4, 4, 1);
        refcount::write_entry(&mut rb0, 5, 4, 1);
        f.write_all_at(&rb0, 2 * cluster_size).unwrap();
    }

    let mut top = Qcow2::open(&top_path, false).unwrap();
    let mut buf = vec![0xaau8; (cluster_size * 4) as usize];
    top.read_at(&mut buf, 0).unwrap();

    // Cluster 0: plain zero masks base.raw.
    assert!(buf[..cluster_size as usize].iter().all(|&b| b == 0));
    // Cluster 1: first 512 bytes from mid (0x33), rest from base.raw (0x22).
    assert!(
        buf[cluster_size as usize..cluster_size as usize + 512]
            .iter()
            .all(|&b| b == 0x33)
    );
    assert!(
        buf[cluster_size as usize + 512..(2 * cluster_size) as usize]
            .iter()
            .all(|&b| b == 0x22)
    );
    // Cluster 2: preallocated zero masks mid.qcow2 and stale host bytes.
    assert!(
        buf[(2 * cluster_size) as usize..(3 * cluster_size) as usize]
            .iter()
            .all(|&b| b == 0)
    );
    // Cluster 3: beyond backing chain -> zeros.
    assert!(buf[(3 * cluster_size) as usize..].iter().all(|&b| b == 0));

    // Partial write to preallocated zero cluster 2 must reuse cluster 5 and zero the untouched part.
    top.write_at(&[0x77u8; 512], 2 * cluster_size + 512)
        .unwrap();
    let mut c2 = vec![0u8; cluster_size as usize];
    top.read_at(&mut c2, 2 * cluster_size).unwrap();
    assert!(c2[..512].iter().all(|&b| b == 0));
    assert!(c2[512..1024].iter().all(|&b| b == 0x77));
    assert!(c2[1024..].iter().all(|&b| b == 0));
    assert_eq!(
        top.map_contiguous_extent(2 * cluster_size, 512, true)
            .unwrap(),
        Some(5 * cluster_size)
    );

    // Partial write to cluster 1 in top performs COW from mid+base without modifying mid or base.
    top.write_at(&[0x88u8; 256], cluster_size + 256).unwrap();
    let mut c1 = vec![0u8; cluster_size as usize];
    top.read_at(&mut c1, cluster_size).unwrap();
    assert!(c1[..256].iter().all(|&b| b == 0x33));
    assert!(c1[256..512].iter().all(|&b| b == 0x88));
    assert!(c1[512..].iter().all(|&b| b == 0x22));

    // Verify base.raw was untouched.
    assert_eq!(fs::read(&base_raw).unwrap(), base_bytes);
}

#[test]
fn test_refcount_table_growth() {
    // cluster_size = 512, refcount_order = 6 (64-bit refcounts):
    // - 64 entries per refcount block
    // - 64 entries per refcount table cluster -> initial table covers 4096 clusters (2 MiB).
    // Writing 4200 guest clusters forces allocating many refcount blocks AND growing the refcount table!
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("grow_rt.qcow2");
    let cluster_bits = 9;
    let cluster_size = 1u64 << cluster_bits;
    let num_clusters = 4200u64;
    let virtual_size = num_clusters * cluster_size;
    create_empty_qcow2(&path, 3, cluster_bits, 6, virtual_size, None);

    {
        let mut img = Qcow2::open(&path, false).unwrap();
        let mut sector = [0u8; 512];
        for i in 0..num_clusters {
            sector[..8].copy_from_slice(&i.to_le_bytes());
            sector[504..512].copy_from_slice(&(!i).to_le_bytes());
            img.write_at(&sector, i * cluster_size).unwrap();
        }
        // Old refcount table cluster (cluster 1) should have been freed back to rc=0 (or reused).
        assert!(img.refcounts.as_ref().unwrap().table_clusters() >= 2);
        img.flush().unwrap();
    }

    // Reopen and verify every single written cluster.
    let mut img = Qcow2::open(&path, true).unwrap();
    let mut sector = [0u8; 512];
    for i in 0..num_clusters {
        img.read_at(&mut sector, i * cluster_size).unwrap();
        assert_eq!(&sector[..8], &i.to_le_bytes());
        assert_eq!(&sector[504..512], &(!i).to_le_bytes());
    }
}

#[test]
fn test_unaligned_virtual_size() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("unaligned.qcow2");
    create_empty_qcow2(&path, 3, 12, 4, 461, None);

    let mut img = Qcow2::open(&path, false).unwrap();
    assert_eq!(img.size(), 461);

    // Writing a full 512-byte sector succeeds; reading 512 bytes returns 461 written bytes + zero tail.
    let mut write_buf = [0xa5u8; 512];
    write_buf[461..].fill(0xff);
    img.write_at(&write_buf, 0).unwrap();

    let mut read_buf = [0x5au8; 512];
    img.read_at(&mut read_buf, 0).unwrap();
    assert!(read_buf[..461].iter().all(|&b| b == 0xa5));
    assert!(read_buf[461..].iter().all(|&b| b == 0));

    // Reading past virtual_size by a full sector fails with UnexpectedEof.
    let mut big = [0u8; 1024];
    assert_eq!(
        img.read_at(&mut big, 0).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}

#[test]
fn test_qemu_img_interop_v2_v3_compressed_backing_and_growth() {
    if !has_qemu_img() {
        return;
    }
    let dir = TempDir::new().unwrap();

    // 1. Create a patterned raw image and convert it to a compressed v3 QCOW2 image.
    let base_raw = dir.path().join("base.raw");
    let raw_size = 512 * 1024; // 512 KiB (8 x 64 KiB clusters)
    let mut ground_truth = vec![0u8; raw_size];
    for (i, b) in ground_truth.iter_mut().enumerate() {
        // Highly compressible pattern with distinct per-sector tags.
        *b = if i % 64 < 48 {
            ((i / 65536) as u8).wrapping_mul(17)
        } else {
            ((i / 512) ^ (i & 0xff)) as u8
        };
    }
    // Leave cluster 3 all zeros so qemu-img keeps it sparse/zero.
    ground_truth[3 * 65536..4 * 65536].fill(0);
    fs::write(&base_raw, &ground_truth).unwrap();

    let cmpr_qcow2 = dir.path().join("compressed.qcow2");
    run_qemu_img(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "qcow2",
        "-c",
        base_raw.to_str().unwrap(),
        cmpr_qcow2.to_str().unwrap(),
    ]);

    // Read compressed image and verify byte-for-byte match, then perform partial & full COW writes.
    {
        let mut img = Qcow2::open(&cmpr_qcow2, false).unwrap();
        let mut read_back = vec![0u8; raw_size];
        img.read_at(&mut read_back, 0).unwrap();
        assert_eq!(read_back, ground_truth);

        // Partial overwrite inside compressed cluster 1.
        let p1 = vec![0xabu8; 4096];
        img.write_at(&p1, 65536 + 2048).unwrap();
        ground_truth[65536 + 2048..65536 + 6144].copy_from_slice(&p1);

        // Multi-cluster spanning write across compressed cluster 2 and sparse cluster 3.
        let p2: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        img.write_at(&p2, 3 * 65536 - 4096).unwrap();
        ground_truth[3 * 65536 - 4096..3 * 65536 + 4096].copy_from_slice(&p2);

        img.flush().unwrap();
    }
    let expected_cmpr_raw = dir.path().join("expected_cmpr.raw");
    fs::write(&expected_cmpr_raw, &ground_truth).unwrap();
    assert_qemu_img_check_clean(&cmpr_qcow2);
    assert_qemu_img_compare_equal(&cmpr_qcow2, &expected_cmpr_raw);

    // 2. Backing file overlay (v3 and v2) created by qemu-img.
    for (name, compat) in [("overlay_v3.qcow2", "1.1"), ("overlay_v2.qcow2", "0.10")] {
        let overlay = dir.path().join(name);
        run_qemu_img(&[
            "create",
            "-f",
            "qcow2",
            "-o",
            &format!("compat={compat}"),
            "-b",
            "compressed.qcow2",
            "-F",
            "qcow2",
            overlay.to_str().unwrap(),
        ]);
        let mut overlay_truth = ground_truth.clone();
        {
            let mut img = Qcow2::open(&overlay, false).unwrap();
            let mut read_back = vec![0u8; raw_size];
            img.read_at(&mut read_back, 0).unwrap();
            assert_eq!(read_back, overlay_truth);

            // Partial COW write in cluster 0 and full overwrite of cluster 5.
            let patch = vec![0xcdu8; 1024];
            img.write_at(&patch, 1024).unwrap();
            overlay_truth[1024..2048].copy_from_slice(&patch);

            let full = vec![0xefu8; 65536];
            img.write_at(&full, 5 * 65536).unwrap();
            overlay_truth[5 * 65536..6 * 65536].copy_from_slice(&full);
            img.flush().unwrap();
        }
        let expected_overlay_raw = dir.path().join(format!("{name}.raw"));
        fs::write(&expected_overlay_raw, &overlay_truth).unwrap();
        assert_qemu_img_check_clean(&overlay);
        assert_qemu_img_compare_equal(&overlay, &expected_overlay_raw);
    }

    // 3. Refcount table growth on real qemu-img image (512B clusters, 64-bit refcounts, 2200 KiB).
    let grow_qcow2 = dir.path().join("qemu_grow.qcow2");
    let grow_size = 2200 * 1024usize;
    run_qemu_img(&[
        "create",
        "-f",
        "qcow2",
        "-o",
        "cluster_size=512,refcount_bits=64",
        grow_qcow2.to_str().unwrap(),
        &grow_size.to_string(),
    ]);
    let mut grow_truth = vec![0u8; grow_size];
    {
        let mut img = Qcow2::open(&grow_qcow2, false).unwrap();
        let mut chunk = [0u8; 4096];
        for off in (0..grow_size).step_by(4096) {
            for (j, b) in chunk.iter_mut().enumerate() {
                *b = ((off / 4096 + j) & 0xff) as u8;
            }
            img.write_at(&chunk, off as u64).unwrap();
            grow_truth[off..off + 4096].copy_from_slice(&chunk);
        }
        img.flush().unwrap();
    }
    let grow_raw = dir.path().join("qemu_grow.raw");
    fs::write(&grow_raw, &grow_truth).unwrap();
    assert_qemu_img_check_clean(&grow_qcow2);
    assert_qemu_img_compare_equal(&grow_qcow2, &grow_raw);
}

#[test]
fn test_vectored_io_and_contiguous_extent_mapping() {
    let dir = TempDir::new().unwrap();
    let cluster_bits = 12; // 4 KiB
    let cluster_size = 1u64 << cluster_bits;
    let num_clusters = 8u64;
    let virtual_size = cluster_size * num_clusters;

    let base_path = dir.path().join("base.raw");
    let base_data: Vec<u8> = (0..virtual_size as usize)
        .map(|i| ((i / 256) ^ 0xa5) as u8)
        .collect();
    fs::write(&base_path, &base_data).unwrap();

    let overlay_path = dir.path().join("overlay.qcow2");
    create_empty_qcow2(
        &overlay_path,
        3,
        cluster_bits,
        4,
        virtual_size,
        Some(("base.raw", Some("raw"))),
    );

    let mut truth = base_data.clone();
    {
        let mut img = Qcow2::open(&overlay_path, false).unwrap();

        // Full-cluster scatter-gather write to clusters 1 and 2 (sequential -> contiguous on disk),
        // including empty slices interspersed to verify BufCursor skips them cleanly.
        let s0: Vec<u8> = (0..1024).map(|i| (i * 3) as u8).collect();
        let s1: Vec<u8> = (0..3072).map(|i| (i * 5 + 1) as u8).collect();
        let s2: Vec<u8> = (0..2048).map(|i| (i * 7 + 2) as u8).collect();
        let s3: Vec<u8> = (0..2048).map(|i| (i * 11 + 3) as u8).collect();
        let empty: [u8; 0] = [];
        let w_slices = [
            IoSlice::new(&empty),
            IoSlice::new(&s0),
            IoSlice::new(&empty),
            IoSlice::new(&s1),
            IoSlice::new(&s2),
            IoSlice::new(&s3),
            IoSlice::new(&empty),
        ];
        img.write_vectored_at(&w_slices, cluster_size).unwrap();
        let mut off = cluster_size as usize;
        for part in [&s0[..], &s1[..], &s2[..], &s3[..]] {
            truth[off..off + part.len()].copy_from_slice(part);
            off += part.len();
        }

        // Clusters 1 and 2 were allocated back-to-back -> physically contiguous!
        let c1_host = img
            .map_contiguous_extent(cluster_size, cluster_size as usize, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            img.map_contiguous_extent(cluster_size + 512, cluster_size as usize + 1024, true)
                .unwrap(),
            Some(c1_host + 512)
        );

        // Allocate cluster 5 BEFORE cluster 4 so clusters 4 and 5 are fragmented on disk.
        let c5_patch = [0x55u8; 1024];
        img.write_at(&c5_patch, 5 * cluster_size + 512).unwrap();
        truth[(5 * cluster_size + 512) as usize..(5 * cluster_size + 1536) as usize]
            .copy_from_slice(&c5_patch);

        let c4_patch = [0x44u8; 1024];
        img.write_at(&c4_patch, 4 * cluster_size + 1024).unwrap();
        truth[(4 * cluster_size + 1024) as usize..(4 * cluster_size + 2048) as usize]
            .copy_from_slice(&c4_patch);

        // Individual clusters map cleanly, but spanning fragmented 4 -> 5 returns None.
        assert!(
            img.map_contiguous_extent(4 * cluster_size, cluster_size as usize, true)
                .unwrap()
                .is_some()
        );
        assert!(
            img.map_contiguous_extent(5 * cluster_size, cluster_size as usize, true)
                .unwrap()
                .is_some()
        );
        assert!(
            img.map_contiguous_extent(4 * cluster_size + 2048, cluster_size as usize, false)
                .unwrap()
                .is_none()
        );

        // Vectored partial-RMW overwrite spanning contiguous (1..=2), backing (3),
        // and fragmented (4..=5) clusters across uneven slices.
        let p0 = vec![0x91u8; 700];
        let p1 = vec![0x92u8; 4096];
        let p2 = vec![0x93u8; 5000];
        let p3 = vec![0x94u8; 2492]; // total = 12288 (3 clusters) starting mid-cluster 2
        let span_off = 2 * cluster_size + 2048;
        img.write_vectored_at(
            &[
                IoSlice::new(&p0),
                IoSlice::new(&empty),
                IoSlice::new(&p1),
                IoSlice::new(&p2),
                IoSlice::new(&p3),
            ],
            span_off,
        )
        .unwrap();
        let mut off = span_off as usize;
        for part in [&p0[..], &p1[..], &p2[..], &p3[..]] {
            truth[off..off + part.len()].copy_from_slice(part);
            off += part.len();
        }

        // Vectored read covering entire image (backing cluster 0, contiguous 1..=2,
        // newly allocated 3, fragmented 4..=5, backing 6..=7) across irregular slices + empty slices.
        let mut r0 = vec![0u8; 512];
        let mut r1 = vec![0u8; 5000];
        let mut r2 = vec![0u8; 8192];
        let mut r3 = vec![0u8; 9000];
        let mut r4 = vec![0u8; virtual_size as usize - (512 + 5000 + 8192 + 9000)];
        let mut r_empty = [];
        img.read_vectored_at(
            &mut [
                IoSliceMut::new(&mut r_empty),
                IoSliceMut::new(&mut r0),
                IoSliceMut::new(&mut r1),
                IoSliceMut::new(&mut r2),
                IoSliceMut::new(&mut r3),
                IoSliceMut::new(&mut r4),
            ],
            0,
        )
        .unwrap();

        let mut actual = Vec::with_capacity(virtual_size as usize);
        actual.extend_from_slice(&r0);
        actual.extend_from_slice(&r1);
        actual.extend_from_slice(&r2);
        actual.extend_from_slice(&r3);
        actual.extend_from_slice(&r4);
        assert_eq!(actual, truth);

        img.flush().unwrap();
    }

    if has_qemu_img() {
        let expected_raw = dir.path().join("expected.raw");
        fs::write(&expected_raw, &truth).unwrap();
        assert_qemu_img_check_clean(&overlay_path);
        assert_qemu_img_compare_equal(&overlay_path, &expected_raw);
    }
}

#[test]
fn test_metadata_writeback_cache_eviction_and_drop() {
    // 512-byte clusters -> 64 L2 entries per L2 table.
    // Writing across 70 distinct L2 tables (70 * 64 = 4480 guest clusters) forces dirty L2
    // eviction (capacity 64) and dirty refcount block eviction (capacity 16, 256 clusters/block
    // with refcount_order=4 -> >17 refcount blocks!).
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("wb_evict.qcow2");
    let cluster_bits = 9;
    let cluster_size = 1u64 << cluster_bits;
    let l2_entries = cluster_size / 8;
    let num_l2_tables = 70u64;
    let virtual_size = num_l2_tables * l2_entries * cluster_size;
    create_empty_qcow2(&path, 3, cluster_bits, 4, virtual_size, None);

    let mut written_clusters = Vec::new();
    {
        let mut img = Qcow2::open(&path, false).unwrap();
        // Write 1 cluster in each of 70 L2 tables, plus 20 clusters spaced across refcount blocks.
        for l1_idx in 0..num_l2_tables {
            let guest_cluster = l1_idx * l2_entries + (l1_idx % 7);
            let mut data = [0u8; 512];
            data[..8].copy_from_slice(&guest_cluster.to_le_bytes());
            data[504..512].copy_from_slice(&(!guest_cluster).to_le_bytes());
            img.write_at(&data, guest_cluster * cluster_size).unwrap();
            written_clusters.push((guest_cluster, data));
        }
        // Dirty metadata must be buffered in writeback caches before flush.
        assert!(img.inner.l2_cache.dirty_count() > 0);
        assert!(img.refcounts.as_ref().unwrap().dirty_block_count() > 0);

        // Flush metadata clears dirty counts.
        img.flush_metadata().unwrap();
        assert_eq!(img.inner.l2_cache.dirty_count(), 0);
        assert_eq!(img.refcounts.as_ref().unwrap().dirty_block_count(), 0);

        // Write one more cluster and drop WITHOUT calling flush() -> Drop must persist metadata.
        let extra_cluster = 5;
        let extra_data = [0xabu8; 512];
        img.write_at(&extra_data, extra_cluster * cluster_size)
            .unwrap();
        assert!(img.inner.l2_cache.dirty_count() > 0);
        written_clusters.push((extra_cluster, extra_data));
    }

    // Reopen readonly and verify all written clusters (including evicted + drop-flushed ones).
    let mut img = Qcow2::open(&path, true).unwrap();
    let mut buf = [0u8; 512];
    for (guest_cluster, expected) in &written_clusters {
        img.read_at(&mut buf, guest_cluster * cluster_size).unwrap();
        assert_eq!(&buf, expected);
    }
    drop(img);

    if has_qemu_img() {
        assert_qemu_img_check_clean(&path);
    }
}

#[test]
fn test_qcow2_direct_io_sparse_backing_and_compressed() {
    let dir = TempDir::new().unwrap();
    let cluster_bits = 12; // 4 KiB
    let cluster_size = 1u64 << cluster_bits;
    let virtual_size = cluster_size * 8;

    let base_raw = dir.path().join("base.raw");
    let base_data: Vec<u8> = (0..virtual_size as usize)
        .map(|i| ((i / 128) ^ 0x5c) as u8)
        .collect();
    fs::write(&base_raw, &base_data).unwrap();

    let overlay = dir.path().join("direct.qcow2");
    create_empty_qcow2(
        &overlay,
        3,
        cluster_bits,
        4,
        virtual_size,
        Some(("base.raw", Some("raw"))),
    );

    let mut truth = base_data;
    {
        let mut img = match Qcow2::open_direct(&overlay, false, true) {
            Ok(img) => img,
            Err(Error::AccessFile { ref error, .. }) if error.kind() == ErrorKind::InvalidInput => {
                // Older kernels disallow O_DIRECT on tmpfs.
                return;
            }
            Err(e) => panic!("unexpected open_direct error: {e:?}"),
        };

        // Read through backing file under O_DIRECT (both aligned and unaligned buffers).
        let mut buf = vec![0u8; virtual_size as usize];
        img.read_at(&mut buf, 0).unwrap();
        assert_eq!(buf, truth);

        // Full-cluster vectored sparse write (clusters 1..=2) with mixed slice lengths.
        let p0 = vec![0x11u8; 4096];
        let p1 = vec![0x22u8; 1536];
        let p2 = vec![0x33u8; 2560];
        img.write_vectored_at(
            &[IoSlice::new(&p0), IoSlice::new(&p1), IoSlice::new(&p2)],
            cluster_size,
        )
        .unwrap();
        truth[4096..8192].copy_from_slice(&p0);
        truth[8192..8192 + 1536].copy_from_slice(&p1);
        truth[8192 + 1536..12288].copy_from_slice(&p2);

        // Partial COW write in cluster 4.
        let patch = [0x99u8; 512];
        img.write_at(&patch, 4 * cluster_size + 512).unwrap();
        truth[(4 * cluster_size + 512) as usize..(4 * cluster_size + 1024) as usize]
            .copy_from_slice(&patch);

        // Contiguous multi-cluster extent maps cleanly under O_DIRECT.
        assert!(
            img.map_contiguous_extent(cluster_size, 8192, true)
                .unwrap()
                .is_some()
        );

        img.flush().unwrap();
    }

    // Reopen readonly with direct=true and verify full image.
    let mut img = Qcow2::open_direct(&overlay, true, true).unwrap();
    let mut r0 = vec![0u8; 4096];
    let mut r1 = vec![0u8; 12288];
    let mut r2 = vec![0u8; virtual_size as usize - 16384];
    img.read_vectored_at(
        &mut [
            IoSliceMut::new(&mut r0),
            IoSliceMut::new(&mut r1),
            IoSliceMut::new(&mut r2),
        ],
        0,
    )
    .unwrap();
    let mut actual = Vec::with_capacity(virtual_size as usize);
    actual.extend_from_slice(&r0);
    actual.extend_from_slice(&r1);
    actual.extend_from_slice(&r2);
    assert_eq!(actual, truth);
    drop(img);

    if has_qemu_img() {
        let expected_raw = dir.path().join("expected.raw");
        fs::write(&expected_raw, &truth).unwrap();
        assert_qemu_img_check_clean(&overlay);
        assert_qemu_img_compare_equal(&overlay, &expected_raw);
    }
}
