use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::time::Duration;

use xrdap_ffi::{
    xrdap_close, xrdap_connect_swd, xrdap_info, xrdap_open, xrdap_read_static, xrdap_sub_poll,
    xrdap_sub_start, xrdap_sub_stop, xrdap_write_static, XrPollMeta, XrProbe, XrReadItem,
    XrSubItem, XrVendorInfo, XrWriteItem, XRDAP_ERR_BUFFER_TOO_SMALL, XRDAP_ERR_INVALID_ARG,
    XRDAP_FFI_ABI_VERSION, XRDAP_OK,
};
use xrdap_sim::Sim;

fn read_err(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn decode_u64(src: &[u8]) -> u64 {
    u64::from_le_bytes(src[0..8].try_into().unwrap())
}

fn decode_i64(src: &[u8]) -> i64 {
    i64::from_le_bytes(src[0..8].try_into().unwrap())
}

fn decode_u32(src: &[u8]) -> u32 {
    u32::from_le_bytes(src[0..4].try_into().unwrap())
}

#[test]
fn end_to_end_tcp_sim_read_sample_drain_stop() {
    let sim = Sim::new();
    // Load test RAM values at 0x2000_0100 (u32 counter) and 0x2000_0104 (u16), 0x2000_0106 (u8).
    sim.load(0x2000_0100, &0x1122_3344u32.to_le_bytes());
    sim.load(0x2000_0104, &0xABCDu16.to_le_bytes());
    sim.load(0x2000_0106, &[0x5Au8]);
    sim.load(0x2000_0108, &0x0123_4567_89AB_CDEFu64.to_le_bytes());
    sim.add_counter(0x2000_0100, 4, 1000);
    let addr = sim.serve_tcp();

    let spec = CString::new(format!("tcp:{addr}")).unwrap();
    let mut err_buf = [0 as c_char; 512];
    let mut probe: *mut XrProbe = std::ptr::null_mut();

    let rc = unsafe {
        xrdap_open(
            spec.as_ptr(),
            2000,
            &mut probe,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK, "open failed: {}", read_err(&err_buf));
    assert!(!probe.is_null());

    let mut dpidr: u32 = 0;
    let rc = unsafe {
        xrdap_connect_swd(
            probe,
            4_000_000,
            &mut dpidr,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK, "connect failed: {}", read_err(&err_buf));
    assert_eq!(dpidr, xrdap_sim::DPIDR);

    let mut info = XrVendorInfo::default();
    let rc = unsafe { xrdap_info(probe, &mut info, err_buf.as_mut_ptr(), err_buf.len()) };
    assert_eq!(rc, XRDAP_OK, "info failed: {}", read_err(&err_buf));
    assert_eq!(info.version, 2);
    assert_eq!(info.features, xrdap_sim::FEATURES);
    assert_eq!(info.packet_size, xrdap_sim::PACKET_SIZE as u32);
    assert_eq!(info.max_items, xrdap_sim::MAX_ITEMS as u16);

    // Static read: CPUID + RAM u16 + faulting address (0x5000_0000 -> status 0x1F) + u64
    let read_items = [
        XrReadItem {
            ap: 0,
            size: 4,
            id: 1,
            addr: 0xE000_ED00,
        },
        XrReadItem {
            ap: 0,
            size: 2,
            id: 2,
            addr: 0x2000_0104,
        },
        XrReadItem {
            ap: 0,
            size: 4,
            id: 3,
            addr: 0x5000_0000,
        },
        XrReadItem {
            ap: 0,
            size: 8,
            id: 4,
            addr: 0x2000_0108,
        },
    ];
    let mut read_vals = [0u64; 4];
    let mut read_statuses = [0xFFu8; 4];
    let rc = unsafe {
        xrdap_read_static(
            probe,
            read_items.as_ptr(),
            read_items.len() as u32,
            read_vals.as_mut_ptr(),
            read_statuses.as_mut_ptr(),
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK, "read failed: {}", read_err(&err_buf));
    assert_eq!(read_statuses, [0x00, 0x00, 0x1F, 0x00]);
    assert_eq!(read_vals[0], xrdap_sim::CPUID as u64);
    assert_eq!(read_vals[1], 0xABCD);
    assert_eq!(read_vals[2], 0);
    assert_eq!(read_vals[3], 0x0123_4567_89AB_CDEF);

    // Static write: update u16 and u64, then read back to verify
    let write_items = [
        XrWriteItem {
            ap: 0,
            size: 2,
            id: 1,
            addr: 0x2000_0104,
            value: 0xBEEF,
        },
        XrWriteItem {
            ap: 0,
            size: 8,
            id: 2,
            addr: 0x2000_0108,
            value: 0xFEDC_BA98_7654_3210,
        },
    ];
    let mut write_statuses = [0xFFu8; 2];
    let rc = unsafe {
        xrdap_write_static(
            probe,
            write_items.as_ptr(),
            write_items.len() as u32,
            write_statuses.as_mut_ptr(),
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK, "write failed: {}", read_err(&err_buf));
    assert_eq!(write_statuses, [0x00, 0x00]);

    let rc = unsafe {
        xrdap_read_static(
            probe,
            read_items.as_ptr(),
            read_items.len() as u32,
            read_vals.as_mut_ptr(),
            read_statuses.as_mut_ptr(),
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK);
    assert_eq!(read_vals[1], 0xBEEF);
    assert_eq!(read_vals[3], 0xFEDC_BA98_7654_3210);

    // Start sampling 4 items (1 valid counter, 1 valid u8, 1 faulting address, 1 valid u64)
    let sub_items = [
        XrSubItem {
            ap: 0,
            size: 4,
            id: 10,
            addr: 0x2000_0100,
            div: 1,
            phase: 0,
            has_phase: 1,
        },
        XrSubItem {
            ap: 0,
            size: 1,
            id: 11,
            addr: 0x2000_0106,
            div: 1,
            phase: 0,
            has_phase: 1,
        },
        XrSubItem {
            ap: 0,
            size: 4,
            id: 12,
            addr: 0x5000_0000,
            div: 1,
            phase: 0,
            has_phase: 1,
        },
        XrSubItem {
            ap: 0,
            size: 8,
            id: 13,
            addr: 0x2000_0108,
            div: 1,
            phase: 0,
            has_phase: 1,
        },
    ];
    let rc = unsafe {
        xrdap_sub_start(
            probe,
            1000,
            0,
            sub_items.as_ptr(),
            sub_items.len() as u32,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK, "sub_start failed: {}", read_err(&err_buf));
    assert!(sim.is_sampling());

    // Let the simulator accumulate some frames
    std::thread::sleep(Duration::from_millis(25));

    let stride = 32 + 8 * sub_items.len();
    // Check buffer-too-small does not discard frames
    let mut tiny_buf = [0u8; 16];
    let mut meta = XrPollMeta::default();
    let rc = unsafe {
        xrdap_sub_poll(
            probe,
            tiny_buf.as_mut_ptr(),
            tiny_buf.len() as u32,
            &mut meta,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_ERR_BUFFER_TOO_SMALL);
    assert_eq!(meta.frame_stride as usize, stride);

    // Drain 1 frame at a time to exercise pending_frames queue across calls
    let mut one_frame_buf = vec![0u8; stride];
    let mut ticks = Vec::new();
    let mut host_times = Vec::new();
    let mut counters = Vec::new();

    for _ in 0..4 {
        let rc = unsafe {
            xrdap_sub_poll(
                probe,
                one_frame_buf.as_mut_ptr(),
                one_frame_buf.len() as u32,
                &mut meta,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(rc, XRDAP_OK, "poll 1 failed: {}", read_err(&err_buf));
        assert_eq!(meta.abi_version, XRDAP_FFI_ABI_VERSION);
        assert_eq!(meta.item_count, 4);
        assert_eq!(meta.frame_stride as usize, stride);
        assert_eq!(meta.written_frames, 1);
        ticks.push(decode_u64(&one_frame_buf[0..8]));
        host_times.push(decode_i64(&one_frame_buf[16..24]));
        assert_eq!(decode_u32(&one_frame_buf[24..28]), 0b1111);
        assert_eq!(decode_u32(&one_frame_buf[28..32]), 0b0100);
        counters.push(decode_u32(&one_frame_buf[32..36]));
        assert_eq!(decode_u64(&one_frame_buf[40..48]), 0x5A);
        assert_eq!(decode_u64(&one_frame_buf[48..56]), 0);
        assert_eq!(decode_u64(&one_frame_buf[56..64]), 0xFEDC_BA98_7654_3210);
    }

    // Stop sampling, then drain all pending + probe remaining frames
    let rc = unsafe { xrdap_sub_stop(probe, err_buf.as_mut_ptr(), err_buf.len()) };
    assert_eq!(rc, XRDAP_OK, "sub_stop failed: {}", read_err(&err_buf));
    assert!(!sim.is_sampling());

    let mut big_buf = vec![0u8; stride * 128];
    loop {
        let rc = unsafe {
            xrdap_sub_poll(
                probe,
                big_buf.as_mut_ptr(),
                big_buf.len() as u32,
                &mut meta,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(rc, XRDAP_OK, "drain poll failed: {}", read_err(&err_buf));
        for i in 0..meta.written_frames as usize {
            let f = &big_buf[i * stride..(i + 1) * stride];
            ticks.push(decode_u64(&f[0..8]));
            host_times.push(decode_i64(&f[16..24]));
            counters.push(decode_u32(&f[32..36]));
            assert_eq!(decode_u32(&f[24..28]), 0b1111);
            assert_eq!(decode_u32(&f[28..32]), 0b0100);
            assert_eq!(decode_u64(&f[56..64]), 0xFEDC_BA98_7654_3210);
        }
        if meta.pending_frames == 0 && meta.remaining_bytes == 0 && meta.sampling_on_probe == 0 {
            break;
        }
    }

    assert!(
        ticks.len() >= 10,
        "expected >=10 frames, got {}",
        ticks.len()
    );
    for w in ticks.windows(2) {
        assert_eq!(w[1], w[0] + 1, "tick gap or duplicate across drain: {w:?}");
    }
    for w in host_times.windows(2) {
        assert!(
            w[1] > w[0],
            "host_unix_us must be strictly monotonic: {w:?}"
        );
    }
    for w in counters.windows(2) {
        assert_eq!(w[1].wrapping_sub(w[0]), 1, "counter delta mismatch: {w:?}");
    }

    unsafe { xrdap_close(probe) };
    unsafe { xrdap_close(std::ptr::null_mut()) };
}

#[test]
fn validation_and_error_reporting() {
    let sim = Sim::new();
    let addr = sim.serve_tcp();
    let spec = CString::new(format!("tcp:{addr}")).unwrap();
    let mut err_buf = [0 as c_char; 256];
    let mut probe: *mut XrProbe = std::ptr::null_mut();

    let rc = unsafe {
        xrdap_open(
            spec.as_ptr(),
            2000,
            &mut probe,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_OK);

    // Null handle returns XRDAP_ERR_INVALID_ARG with message
    let mut info = XrVendorInfo::default();
    let rc = unsafe {
        xrdap_info(
            std::ptr::null_mut(),
            &mut info,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_ERR_INVALID_ARG);
    assert!(!read_err(&err_buf).is_empty());

    // Invalid size = 3
    let bad_size = [XrReadItem {
        ap: 0,
        size: 3,
        id: 1,
        addr: 0x2000_0000,
    }];
    let mut val = 0u64;
    let mut st = 0u8;
    let rc = unsafe {
        xrdap_read_static(
            probe,
            bad_size.as_ptr(),
            1,
            &mut val,
            &mut st,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_ERR_INVALID_ARG);
    assert!(read_err(&err_buf).contains("size"));

    // Unaligned u32 address
    let unaligned = [XrReadItem {
        ap: 0,
        size: 4,
        id: 1,
        addr: 0x2000_0002,
    }];
    let rc = unsafe {
        xrdap_read_static(
            probe,
            unaligned.as_ptr(),
            1,
            &mut val,
            &mut st,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_ERR_INVALID_ARG);
    assert!(read_err(&err_buf).contains("aligned"));

    // Invalid size for write_static
    let bad_write = [XrWriteItem {
        ap: 0,
        size: 3,
        id: 1,
        addr: 0x2000_0000,
        value: 1,
    }];
    let rc = unsafe {
        xrdap_write_static(
            probe,
            bad_write.as_ptr(),
            1,
            &mut st,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    assert_eq!(rc, XRDAP_ERR_INVALID_ARG);
    assert!(read_err(&err_buf).contains("size"));

    unsafe { xrdap_close(probe) };
}
