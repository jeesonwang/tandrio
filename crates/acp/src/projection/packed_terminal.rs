//! Disk-only representation of a V2 cumulative terminal output snapshot.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chat::PACKED_TERMINAL_CODEC;
use miniz_oxide::inflate::core::{
    decompress,
    inflate_flags::{TINFL_FLAG_PARSE_ZLIB_HEADER, TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF},
    DecompressorOxide,
};
use miniz_oxide::inflate::TINFLStatus;
use serde_json::Value;
use std::sync::Arc;

const MAX_RAW: usize = 64 * 1024;

fn encode_bound(raw: usize) -> usize {
    raw.div_ceil(3) * 4
}

// The tested macOS writer uses a fixed positive arena cap. All readers use
// the same portable decoder, including targets that always write plain rows.
#[cfg(target_os = "macos")]
pub(super) use encoder::pack;

#[cfg(target_os = "macos")]
mod encoder {
    use super::{encode_bound, Arc, Value, MAX_RAW, PACKED_TERMINAL_CODEC, STANDARD};
    use base64::Engine as _;
    use serde_json::json;
    use std::{
        ffi::{c_char, c_int, c_uint, c_ulong, c_void},
        mem, ptr,
    };

    const MIN_WIRE: usize = 128;
    const ARENA_BYTES: usize = 192 * 1024;

    type Alloc = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> *mut c_void;
    type Free = unsafe extern "C" fn(*mut c_void, *mut c_void);

    #[repr(C)]
    struct Stream {
        next_in: *const u8,
        avail_in: c_uint,
        total_in: c_ulong,
        next_out: *mut u8,
        avail_out: c_uint,
        total_out: c_ulong,
        message: *mut c_char,
        state: *mut c_void,
        alloc: Option<Alloc>,
        free: Option<Free>,
        opaque: *mut c_void,
        data_type: c_int,
        adler: c_ulong,
        reserved: c_ulong,
    }

    #[link(name = "z")]
    unsafe extern "C" {
        fn zlibVersion() -> *const c_char;
        fn deflateInit2_(
            stream: *mut Stream,
            level: c_int,
            method: c_int,
            window_bits: c_int,
            mem_level: c_int,
            strategy: c_int,
            version: *const c_char,
            size: c_int,
        ) -> c_int;
        fn deflate(stream: *mut Stream, flush: c_int) -> c_int;
        fn deflateEnd(stream: *mut Stream) -> c_int;
    }

    struct Arena {
        // The fixed arena has 16-byte alignment, including every suballocation.
        memory: Vec<u128>,
        used: usize,
    }

    unsafe extern "C" fn alloc(opaque: *mut c_void, count: c_uint, size: c_uint) -> *mut c_void {
        let Some(amount) = (count as usize).checked_mul(size as usize) else {
            return ptr::null_mut();
        };
        // SAFETY: zlib invokes this with the single synchronous codec call's Arena pointer.
        let arena = unsafe { &mut *opaque.cast::<Arena>() };
        let Some(end) = arena
            .used
            .checked_add(amount)
            .and_then(|x| x.checked_add(15))
            .map(|x| x & !15)
        else {
            return ptr::null_mut();
        };
        if end > ARENA_BYTES {
            return ptr::null_mut();
        }
        let begin = arena.used;
        arena.used = end;
        // SAFETY: checked bounded, aligned bump allocation inside the exclusive arena.
        unsafe {
            arena
                .memory
                .as_mut_ptr()
                .cast::<u8>()
                .add(begin)
                .cast::<c_void>()
        }
    }

    unsafe extern "C" fn free(_: *mut c_void, _: *mut c_void) {
        // All codec allocations are in the arena, which frees as one owner.
    }

    fn compress(input: &[u8], output: &mut [u8]) -> Option<usize> {
        let mut arena = Arena {
            memory: vec![0; ARENA_BYTES / mem::size_of::<u128>()],
            used: 0,
        };
        let mut stream = Stream {
            next_in: input.as_ptr(),
            avail_in: input.len().try_into().ok()?,
            total_in: 0,
            next_out: output.as_mut_ptr(),
            avail_out: output.len().try_into().ok()?,
            total_out: 0,
            message: ptr::null_mut(),
            state: ptr::null_mut(),
            alloc: Some(alloc),
            free: Some(free),
            opaque: (&mut arena as *mut Arena).cast(),
            data_type: 0,
            adler: 0,
            reserved: 0,
        };
        let size = mem::size_of::<Stream>() as c_int;
        // SAFETY: C-layout stream, arrays and allocator remain live for this synchronous call.
        // memLevel=1 limits compressor tables. The allocator enforces the stronger arena cap.
        let (rc, end) = unsafe {
            if deflateInit2_(&mut stream, 1, 8, 15, 1, 0, zlibVersion(), size) != 0 {
                return None;
            }
            let rc = deflate(&mut stream, 4);
            let end = deflateEnd(&mut stream);
            (rc, end)
        };
        // Z_STREAM_END plus exact consumed input rejects trailing bytes and truncation.
        (rc == 1
            && end == 0
            && stream.total_in as usize == input.len()
            && stream.total_out as usize <= output.len())
        .then_some(stream.total_out as usize)
    }

    pub(in crate::projection) fn pack(
        update: &mut Value,
        budget: &Arc<protocol::ContentBudget>,
    ) -> bool {
        let Some(data) = update["output"]["data"].as_str() else {
            return false;
        };
        let incoming = data.len();
        if incoming < MIN_WIRE || incoming % 4 != 0 || incoming > encode_bound(MAX_RAW) {
            return false;
        }
        let raw_bound = (incoming / 4) * 3;
        let scratch_bound = ARENA_BYTES + 2 * raw_bound + 2 * incoming + 512;
        // Optional short-lived work uses spare shared bytes. Any refusal keeps the ordinary row.
        let Ok(_scratch) = budget.try_reserve_shared_bytes(scratch_bound) else {
            return false;
        };
        let mut raw = vec![0; raw_bound];
        let Ok(size) = STANDARD.decode_slice(data, &mut raw) else {
            return false;
        };
        raw.truncate(size);
        if raw.is_empty() || raw.len() > MAX_RAW || STANDARD.encode(&raw) != data {
            return false;
        }
        let mut compressed = vec![0; raw.len()];
        let Some(size) = compress(&raw, &mut compressed) else {
            return false;
        };
        let encoded = STANDARD.encode(&compressed[..size]);
        if encoded.len() + 128 >= incoming {
            return false;
        }
        update["output"]["data"] =
            json!({"codec": PACKED_TERMINAL_CODEC, "size": raw.len(), "data": encoded});
        true
    }
}

pub(super) fn unpack(
    update: &mut Value,
    budget: &Arc<protocol::ContentBudget>,
) -> crate::AcpResult<protocol::ContentReservation> {
    let invalid = || crate::ProtocolError::internal("invalid packed terminal projection");
    let budget_error = || crate::ProtocolError::internal("history replay content budget exceeded");
    let data = &update["output"]["data"];
    if update["sessionUpdate"] != "terminal_update" || data["codec"] != PACKED_TERMINAL_CODEC {
        return Err(invalid());
    }
    let raw_len = data["size"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (1..=MAX_RAW).contains(n))
        .ok_or_else(invalid)?;
    let encoded = data["data"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() % 4 == 0 && s.len() <= encode_bound(raw_len))
        .ok_or_else(invalid)?;
    let packed_bound = (encoded.len() / 4) * 3;
    // Fund the restored wire data and conversion copies for the lifetime of
    // the replay segment. Codec and compressed buffers are temporary.
    let hold = budget
        .try_reserve(0, encode_bound(raw_len) * 6 + 2048)
        .map_err(|_| budget_error())?;
    let _scratch = budget
        .try_reserve_shared_bytes(
            2 * std::mem::size_of::<DecompressorOxide>() + packed_bound + raw_len + 2048,
        )
        .map_err(|_| budget_error())?;
    let mut packed = vec![0; packed_bound];
    let count = STANDARD
        .decode_slice(encoded, &mut packed)
        .map_err(|_| invalid())?;
    if count > raw_len {
        return Err(invalid());
    }
    let mut raw = vec![0; raw_len];
    let mut decoder = DecompressorOxide::new();
    let (status, consumed, produced) = decompress(
        &mut decoder,
        &packed[..count],
        &mut raw,
        0,
        TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    if status != TINFLStatus::Done || consumed != count || produced != raw_len {
        return Err(invalid());
    }
    update["output"]["data"] = Value::String(STANDARD.encode(raw));
    Ok(hold)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_portably_and_rejects_invalid_members_before_replay() {
        // zlib member for exactly 96 ASCII 'a' bytes, independent of the writer.
        const MEMBER: &str = "eJxLTKQtAADk6iRh";
        let data = json!({
            "sessionUpdate":"terminal_update",
            "output":{"data":{"codec":PACKED_TERMINAL_CODEC,"size":96,"data":MEMBER}}
        });
        let budget = protocol::ContentBudget::new(0, 128 * 1024);
        let mut decoded = data.clone();
        let hold = unpack(&mut decoded, &budget).unwrap();
        assert_eq!(decoded["output"]["data"], STANDARD.encode([b'a'; 96]));
        drop(hold);
        assert_eq!(budget.snapshot().bytes, 0);

        let empty = protocol::ContentBudget::new(0, 0);
        assert!(unpack(&mut data.clone(), &empty).is_err());
        for raw_size in [0, 95, 97, MAX_RAW + 1] {
            let mut wrong_size = data.clone();
            wrong_size["output"]["data"]["size"] = json!(raw_size);
            assert!(unpack(&mut wrong_size, &budget).is_err());
            assert_eq!(budget.snapshot().bytes, 0);
        }
        let member = STANDARD.decode(MEMBER).unwrap();
        let mut trailing = member.clone();
        trailing.push(0);
        let mut bad_checksum = member.clone();
        *bad_checksum.last_mut().unwrap() ^= 1;
        for wrong_data in [
            trailing.as_slice(),
            bad_checksum.as_slice(),
            &member[..member.len() - 1],
        ] {
            let mut wrong_member = data.clone();
            wrong_member["output"]["data"]["data"] = json!(STANDARD.encode(wrong_data));
            assert!(unpack(&mut wrong_member, &budget).is_err());
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }
}
