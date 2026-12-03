//! Per-GPU routing of RM escapes for GA10x GPUs run by GSP-RM (`ga10x.rs`), as NVIDIA's split RM does it.
//!
//! Every escape goes to nvdriver's own server (`Node`) first. Devices (0x80) and subdevices (0x2080) made on a GA10x
//! GPU are mirrored into its GSP-RM with the same client / object handles (the client itself is created there on
//! first use per GPU, as NVIDIA's kernel side does for its `RS_FLAGS_ALLOC_RPC_TO_PHYS_RM` classes), and so are the
//! objects that only GSP-RM can run (channel groups, context shares, channels, compute and copy objects, events, the
//! debugger, BinaryApi): those get their kernel-side parts from `ga10x_objects.rs`. Controls aimed at a mirrored
//! object go to GSP-RM after the checks NVIDIA's kernel side makes before it routes one (`rmControlValidateClient
//! PrivilegeAccess`, `serverControl_ValidateCookie`: INTERNAL controls refused, PRIVILEGED ones for root only,
//! controls marked neither NON_PRIVILEGED nor PRIVILEGED kernel-only; the parameter size; the caller owns the
//! client); the controls that are the kernel side's own are answered here; when GSP-RM refuses one, nvdriver's own
//! answer is used. Frees and file closes are mirrored. All entry points run under the RM API node's lock.
use crate::ga10x::{self, Ga10xGpu};
use crate::ga10x_objects as objs;
use crate::rmapi_node::Node;
use nv_rs_core::gpu::ga10x_gsp as fw;
use nv_rs_core::rmapi::pid_info as pi;

unsafe extern "C" {
    fn nv_rs_ga10x_note(
        pci: *mut core::ffi::c_void,
        what: *const u8,
        a: u64,
        b: u64,
        c: u64,
        d: u64,
    );
    fn nv_rs_ga10x_route_trace() -> bool;
    fn nv_rs_os_capable_admin() -> bool;
    fn nv_rs_os_capable_nice() -> bool;
    fn nv_rs_rmapi_os_page_dma(gpu_id: u32, token: u64, page_index: u64, dma: *mut u64) -> u32;
    fn nv_rs_rmapi_file_post(owner: u64);
    #[cfg(not(test))]
    fn nv_rs_hwmon_update_sample(
        gpu_id: u32,
        sample: *const nv_rs_core::gpu::hwmon_telemetry::HwmonSample,
    );
}

const CLASS_ROOT: u32 = 0;
const ST_INSUFFICIENT_PERMISSIONS: u32 = 0x1b;
const ST_INVALID_ARGUMENT: u32 = 0x1f;
const ST_INVALID_STATE: u32 = 0x40;
const ST_NOT_SUPPORTED: u32 = 0x56;
const ST_NO_MEMORY: u32 = 0x51;

const RMCTRL_PRIVILEGED: u32 = 0x4;
const RMCTRL_NON_PRIVILEGED: u32 = 0x8;
const RMCTRL_INTERNAL: u32 = 0x80;

/// Multi-generation GSP-RM channel (GPFIFO) classes (Turing through Blackwell).
#[inline]
fn is_gsp_channel_class(class: u32) -> bool {
    matches!(class, 0xc46f | 0xc56f | 0xc86f | 0xc96f | 0xca6f)
}

/// Multi-generation GSP-RM GR compute / 3D / 2D / I2M classes (Turing through Blackwell).
#[inline]
fn is_gsp_gr_class(class: u32) -> bool {
    matches!(
        class,
        0x902d
            | 0xa140
            | 0xc5c0
            | 0xc6c0
            | 0xc7c0
            | 0xc9c0
            | 0xcbc0
            | 0xcdc0
            | 0xcec0
            | 0xc597
            | 0xc697
            | 0xc797
            | 0xc997
            | 0xcb97
            | 0xcd97
            | 0xce97
    )
}

/// Multi-generation GSP-RM copy engine classes (Turing through Blackwell).
#[inline]
fn is_gsp_copy_class(class: u32) -> bool {
    matches!(class, 0xc5b5 | 0xc6b5 | 0xc7b5 | 0xc8b5 | 0xc9b5 | 0xcab5)
}

#[inline]
fn is_gsp_media_class(class: u32) -> bool {
    fw::is_gsp_media_class(class)
}

fn trace(what: &'static [u8], a: u32, b: u32, c: u32, d: u32) {
    unsafe {
        if nv_rs_ga10x_route_trace() {
            nv_rs_ga10x_note(
                core::ptr::null_mut(),
                what.as_ptr(),
                u64::from(a),
                u64::from(b),
                u64::from(c),
                u64::from(d),
            );
        }
    }
}

fn err(r: Result<u32, i32>) -> u32 {
    match r {
        Ok(st) => st,
        Err(e) => 0x8000_0000 | e as u32,
    }
}

/// An escape's status for a transport failure.
fn status(r: Result<u32, i32>) -> u32 {
    match r {
        Ok(st) => st,
        Err(_) => ST_INVALID_STATE,
    }
}

#[derive(Clone, Copy)]
struct Mirror {
    used: bool,
    gpu: u32,
    owner: u64,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
}

const EMPTY: Mirror = Mirror {
    used: false,
    gpu: 0,
    owner: 0,
    client: 0,
    parent: 0,
    object: 0,
    class: 0,
};
const MAX_MIRRORS: usize = 1024;
static mut MIRRORS: [Mirror; MAX_MIRRORS] = [EMPTY; MAX_MIRRORS];

fn table() -> &'static mut [Mirror; MAX_MIRRORS] {
    unsafe { &mut *core::ptr::addr_of_mut!(MIRRORS) }
}

fn rd(b: &[u8], off: usize) -> u32 {
    fw::rd32(b, off).unwrap_or(0)
}

fn wr(b: &mut [u8], off: usize, v: u32) {
    let _ = fw::wr32(b, off, v);
}

/// Parameter scratch for the GSP-side copies (all callers hold the RM API node's lock).
static mut SCRATCH: [u8; 4096] = [0; 4096];

fn scratch(len: usize) -> &'static mut [u8] {
    let b = unsafe { &mut *core::ptr::addr_of_mut!(SCRATCH) };
    let b = &mut b[..len.min(4096)];
    fw::zero(b);
    b
}

/// Returns `true` when a staged GSP-RM RPC result is ambiguous (post-publication transport/wait
/// error or `NV_ERR_TIMEOUT` `0x65`), distinguishing pre-publication errors (`Err((_, false))`,
/// such as an already-stopped transport returning `ENODEV` before push) from post-publication
/// failures (`Err((_, true))`, including `ENODEV` if `drop_message` stops the transport in `wait`).
#[inline]
fn is_ga10x_ambiguous_staged(r: Result<u32, (i32, bool)>) -> bool {
    matches!(r, Ok(0x65) | Err((_, true)))
}

#[inline]
fn classify_ga10x_interleave_result(
    r: Result<u32, (i32, bool)>,
) -> (nv_rs_core::gpu_nice::SchedSyncOutcome, bool) {
    use nv_rs_core::gpu_nice::SchedSyncOutcome;
    match r {
        Ok(0) => (SchedSyncOutcome::Applied, false),
        Ok(0x65) => (SchedSyncOutcome::PartialUnknown, true),
        Ok(_) => (SchedSyncOutcome::UnchangedFailed, false),
        Err((e, published)) => {
            if e == crate::ga10x_gsp::ETIMEDOUT {
                (
                    if published {
                        SchedSyncOutcome::PartialUnknown
                    } else {
                        SchedSyncOutcome::UnchangedFailed
                    },
                    true,
                )
            } else if published {
                (SchedSyncOutcome::PartialUnknown, false)
            } else {
                (SchedSyncOutcome::UnchangedFailed, false)
            }
        }
    }
}

#[inline]
fn classify_ga10x_preempt_result(
    r: Result<u32, (i32, bool)>,
) -> (nv_rs_core::gpu_nice::PreemptSyncOutcome, bool) {
    use nv_rs_core::gpu_nice::PreemptSyncOutcome;
    match r {
        Ok(0) => (PreemptSyncOutcome::Applied, false),
        Ok(0x65) | Err((_, true)) => (PreemptSyncOutcome::AmbiguousTimeout, true),
        Ok(_) | Err((_, false)) => (PreemptSyncOutcome::Rejected, false),
    }
}

/// Returns `true` when `handle` is still a live `0x2080` subdevice mirror for `(client, gpu)`.
pub(crate) fn is_live_subdevice(client: u32, gpu: u32, handle: u32) -> bool {
    handle != 0 && find(client, handle).is_some_and(|m| m.class == 0x2080 && m.gpu == gpu)
}

fn find(client: u32, object: u32) -> Option<Mirror> {
    table()
        .iter()
        .find(|m| m.used && m.client == client && m.object == object && m.class != CLASS_ROOT)
        .copied()
}

fn find_root(gpu: u32, client: u32) -> Option<Mirror> {
    table()
        .iter()
        .find(|m| m.used && m.class == CLASS_ROOT && m.gpu == gpu && m.client == client)
        .copied()
}

fn add(m: Mirror) -> bool {
    match table().iter_mut().find(|e| !e.used) {
        Some(slot) => {
            *slot = Mirror { used: true, ..m };
            true
        }
        None => false,
    }
}

/// Records a new GSP-RM object; with the table full it is freed in GSP-RM again and the escape fails.
fn record(g: &mut Ga10xGpu, m: Mirror) -> Result<(), u32> {
    if add(m) {
        return Ok(());
    }
    let _ = g.rm_free(m.client, m.parent, m.object);
    objs::obj_free(g, m.client, m.object);
    Err(ST_NO_MEMORY)
}

/// Drops `object` of `client` on `gpu` and every mirror below it (repeated passes: no temporaries); their kernel-side
/// state goes too when `release` (GSP-RM confirmed the free).
#[inline(never)]
fn drop_subtree(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    g: Option<&mut Ga10xGpu>,
    gpu: u32,
    client: u32,
    object: u32,
) {
    let t = table();
    let mut g = g;
    for e in t.iter_mut() {
        if e.used
            && e.gpu == gpu
            && e.client == client
            && e.object == object
            && e.class != CLASS_ROOT
        {
            e.used = false;
            if e.class == 0xa06c || is_gsp_channel_class(e.class) || e.class == 0x2080 {
                gpu_nice.remove_object(client, object);
            }
            if let Some(g) = g.as_deref_mut() {
                objs::obj_free(g, client, object);
            }
        }
    }
    loop {
        let mut changed = false;
        for i in 0..t.len() {
            let e = t[i];
            if !e.used || e.gpu != gpu || e.client != client || e.class == CLASS_ROOT {
                continue;
            }
            let parent_present = t
                .iter()
                .any(|p| p.used && p.gpu == gpu && p.client == client && p.object == e.parent);
            if !parent_present {
                t[i].used = false;
                if e.class == 0xa06c || is_gsp_channel_class(e.class) || e.class == 0x2080 {
                    gpu_nice.remove_object(client, e.object);
                }
                if let Some(g) = g.as_deref_mut() {
                    objs::obj_free(g, client, e.object);
                }
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

fn drop_client(gpu: u32, client: u32) {
    for e in table().iter_mut() {
        if e.used && e.gpu == gpu && e.client == client {
            e.used = false;
        }
    }
}

/// Forgets every mirror of `gpu` (its GSP-RM session ended).
///
/// When called while holding `&mut Node`, pass `Some(&mut node.gpu_nice)` so `RMAPI_NODE_PTR`
/// is not aliased; pass `None` only when no `Node` borrow is active.
pub(crate) fn forget_gpu(gpu: u32, gpu_nice: Option<&mut nv_rs_core::gpu_nice::GpuNiceTable>) {
    for e in table().iter_mut() {
        if e.used && e.gpu == gpu {
            e.used = false;
        }
    }
    match gpu_nice {
        Some(tbl) => tbl.remove_gpu(gpu),
        None => unsafe { crate::rmapi_node::on_gsp_gpu_teardown(gpu) },
    }
}
#[inline(never)]
fn ensure_client(g: &mut Ga10xGpu, client: u32, owner: u64) -> bool {
    if find_root(g.gpu_id, client).is_some() {
        return true;
    }
    // NV0000_ALLOC_PARAMETERS: hClient, processID, processName[100], pOsPidInfo (8-aligned): 120 bytes
    let p = scratch(120);
    wr(p, 0, client);
    wr(p, 4, u32::MAX);
    fw::copy(&mut p[8..17], b"nvidia_rs");
    let r = g.rm_alloc(client, 0, client, CLASS_ROOT, p);
    trace(
        b"alloc client (client, status)\0",
        client,
        client,
        CLASS_ROOT,
        err(r),
    );
    if r != Ok(0) {
        return false;
    }
    let root = Mirror {
        used: true,
        gpu: g.gpu_id,
        owner,
        client,
        parent: 0,
        object: client,
        class: CLASS_ROOT,
    };
    if add(root) {
        return true;
    }
    let _ = g.rm_free(client, 0, client);
    false
}

/// NVIDIA's kernel-side checks for a control before it goes to GSP-RM. `Err(status)` to answer with.
#[inline(never)]
fn validate(cmd: u32, params_len: usize, allow_nice_boost: bool) -> Result<(), u32> {
    let Some(m) = nv_rs_core::rmapi::server::control_info(cmd) else {
        return Err(ST_NOT_SUPPORTED);
    };
    if m.param_size as usize != params_len
        && nv_rs_core::rmapi::server::r620_resized_control(cmd) != Some(params_len as u32)
    {
        return Err(ST_INVALID_ARGUMENT);
    }
    if m.flags & RMCTRL_INTERNAL != 0 {
        return Err(ST_NOT_SUPPORTED);
    }
    let admin = unsafe { nv_rs_os_capable_admin() };
    if m.flags & RMCTRL_PRIVILEGED != 0 && !admin {
        return Err(ST_INSUFFICIENT_PERMISSIONS);
    }
    // Stock RM runs with the resource server's access rights on (`serverConstruct`: bRsAccessEnabled), so the
    // PRIVILEGED_IF_RS_ACCESS_DISABLED flag (0x20) never applies; the control's access right is checked instead
    // (`rsAccessCheckRights`). The only right in 580.178.04's table is RS_ACCESS_NICE (mask 0x2), on five controls:
    // SET_INTERLEAVE_LEVEL of groups and channels and RUNLIST_SET_SCHED_POLICY (these carry 0x20), MAKE_REALTIME
    // and RESTART_RUNLIST. RM grants it to admin callers only (`g_rsAccessMetadata`: ALLOW_PRIVILEGED, checked at
    // every use) — except when `gpu_desktop_boost` permits an allowlisted compositor to request `HIGH` interleave.
    if m.access_right != 0 && !admin && !allow_nice_boost {
        return Err(ST_INSUFFICIENT_PERMISSIONS);
    }
    if m.flags & (RMCTRL_NON_PRIVILEGED | RMCTRL_PRIVILEGED | RMCTRL_INTERNAL) == 0 {
        return Err(ST_INSUFFICIENT_PERMISSIONS); // kernel-only
    }
    Ok(())
}

/// Before native execution: a control aimed at a mirrored object goes to GSP-RM, or is answered here when it is the
/// kernel side's own. `Some(ioctl result)` when handled.
#[inline(never)]
pub(crate) fn pre(
    node: &mut Node,
    owner: u64,
    escape: u32,
    top: &mut [u8],
    params: &mut [u8],
    nested: &mut [u8],
) -> Option<i32> {
    if escape == 0x29 && top.len() >= 16 {
        // NVOS00: hRoot, hObjectParent, hObjectOld, status
        let (client, object) = (rd(top, 0), rd(top, 8));
        if object != client && find(client, object).is_none() {
            if let Some(st) = free_memory_users(&mut node.gpu_nice, client, owner, object) {
                wr(top, 12, st);
                return Some(0);
            }
        }
        return None;
    }
    if escape != 0x2a || top.len() < 32 {
        return None;
    }
    let (client, object, cmd) = (rd(top, 0), rd(top, 4), rd(top, 8));
    let m = find(client, object)?;
    // the caller must own the client (nvdriver's server answers otherwise)
    if find_root(m.gpu, client).is_none_or(|r| r.owner != owner) {
        trace(
            b"control on another file's client: nvdriver's (object, command)\0",
            object,
            cmd,
            0,
            0,
        );
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    let has_nice_cap = unsafe { nv_rs_os_capable_admin() || nv_rs_os_capable_nice() };
    let allow_nice_boost = matches!(cmd, 0xa06c_0107 | 0xa06f_0109)
        && (has_nice_cap
            || (node.gpu_nice.config().desktop_boost
                && params.len() >= 4
                && rd(params, 0) == 2
                && crate::rmapi_node::on_can_unpriv_high_interleave(&node.gpu_nice)));
    if let Err(st) = validate(cmd, params.len(), allow_nice_boost) {
        if st == ST_NOT_SUPPORTED && nv_rs_core::rmapi::server::control_info(cmd).is_none() {
            trace(
                b"control unknown to the tables: nvdriver's (object, command)\0",
                object,
                cmd,
                0,
                0,
            );
            return None; // a command the tables do not know: nvdriver's own answer
        }
        wr(top, 28, st);
        trace(
            b"control refused (object, command, status)\0",
            object,
            cmd,
            st,
            0,
        );
        return Some(0);
    }
    match cmd {
        // NV2080_CTRL_CMD_GPU_GET_PIDS, NV2080_CTRL_CMD_GPU_GET_PID_INFO (NVML's process list): the kernel side's own.
        // GSP-RM knows no processes and answers NOT_SUPPORTED.
        pi::CMD_GET_PIDS if m.class == 0x2080 => {
            let (id_type, id) = (rd(params, 0), rd(params, 4));
            let st = get_pids(node, m.gpu, params);
            wr(top, 28, st);
            trace(
                b"kernel-side: GET_PIDS (idType, id, processes, status)\0",
                id_type,
                id,
                rd(params, 8),
                st,
            );
            return Some(0);
        }
        pi::CMD_GET_PID_INFO if m.class == 0x2080 => {
            let st = get_pid_info(node, m.gpu, params);
            wr(top, 28, st);
            trace(
                b"kernel-side: GET_PID_INFO (entries, first pid, its result, status)\0",
                rd(params, 0),
                rd(params, 8),
                rd(params, 16),
                st,
            );
            return Some(0);
        }
        // NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN
        0xc36f_0108 if is_gsp_channel_class(m.class) && params.len() >= 4 => {
            if let Some(token) = objs::work_submit_token(g, client, object) {
                wr(params, 0, token);
                wr(top, 28, 0);
                trace(
                    b"kernel-side: work submit token (channel, token)\0",
                    object,
                    token,
                    0,
                    0,
                );
                return Some(0);
            }
            trace(
                b"kernel-side: no work submit token (channel)\0",
                object,
                0,
                0,
                0,
            );
        }
        // NVC36F_CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX (kernel-side only on GSP-RM)
        0xc36f_010a if is_gsp_channel_class(m.class) && params.len() >= 4 => {
            let idx = rd(params, 0);
            let st = objs::set_work_submit_token_notif_index(g, client, object, idx);
            wr(top, 28, st);
            trace(
                b"kernel-side: set work submit token notif index (channel, index, status)\0",
                object,
                idx,
                st,
                0,
            );
            return Some(0);
        }
        // NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST: the ChIDs of the listed channels (nvdriver's adapter gives the handle
        // list as nested words and takes the ChIDs back in place); GA10x channels are the kernel side's
        0x0080_170d if m.class == 0x80 && params.len() >= 4 => {
            let count = rd(params, 0) as usize;
            if count == 0 || nested.len() < count * 4 {
                trace(
                    b"channel list: no nested handles (count, nested bytes)\0",
                    count as u32,
                    nested.len() as u32,
                    0,
                    0,
                );
                return None;
            }
            for i in 0..count {
                let h = rd(nested, 4 * i);
                wr(
                    nested,
                    4 * i,
                    objs::channel_chid(g, client, h).unwrap_or(u32::MAX),
                );
            }
            wr(top, 28, 0);
            trace(
                b"kernel-side: channel list (count, first ChID)\0",
                count as u32,
                rd(nested, 0),
                0,
                0,
            );
            return Some(0);
        }
        // NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE: the sum of the channel's context buffers
        0x2080_1218 if params.len() >= 16 => {
            let (mut ids, mut pa, mut size) = ([0u32; 12], [0u64; 12], [0u64; 12]);
            if let Some((_, _, n)) =
                objs::channel_info(g, client, rd(params, 0), &mut ids, &mut pa, &mut size)
            {
                let total: u64 = size[..n].iter().sum();
                wr(params, 8, total as u32);
                wr(params, 12, (total >> 32) as u32);
                wr(top, 28, 0);
                trace(
                    b"kernel-side: context buffer size (channel, bytes)\0",
                    rd(params, 0),
                    total as u32,
                    0,
                    0,
                );
                return Some(0);
            }
        }
        // NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO: GSP-RM cannot read the CPU's clocks
        0x2080_0406 => {
            if let Some(st) = objs::time_correlation(g, params) {
                wr(top, 28, st);
                return Some(0);
            }
        }
        // NV0080_CTRL_CMD_GPU_GET_CLASSLIST (16 bytes: u32 numClasses @ 0, u64 classList @ 8):
        // V1 embeds a user pointer (`nested`); translate to GSP-RM's inline V2 (0x0080_0292, 804 bytes).
        // Used by libnvidia-encode (NVENC) and libnvcuvid (NVDEC) during device/codec discovery.
        0x0080_0201 if m.class == 0x80 && params.len() >= 16 => {
            let list_ptr = u64::from(rd(params, 8)) | (u64::from(rd(params, 12)) << 32);
            let v2 = scratch(804);
            wr(v2, 0, 200);
            let r = g.rm_control(client, object, 0x0080_0292, v2);
            if r != Ok(0) {
                wr(top, 28, status(r));
                return Some(0);
            }
            let total = rd(v2, 0).min(200);
            if list_ptr == 0 {
                wr(params, 0, total);
                wr(top, 28, 0);
                return Some(0);
            }
            let req = rd(params, 0) as usize;
            if req == 0 || req > 200 || nested.len() < req * 4 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let count = req.min(total as usize);
            for i in 0..count {
                wr(nested, i * 4, rd(v2, 4 + i * 4));
            }
            wr(params, 0, count as u32);
            wr(top, 28, 0);
            return Some(0);
        }
        // NV2080_CTRL_CMD_BIOS_GET_INFO: its list is behind a user pointer (nested, up to 32 entries in v1);
        // GSP-RM gets BIOS_GET_INFO_V2 (0x20800810: count, 15 inline { index, data }; 124 bytes) in bounded
        // chunks of at most 15 entries so live VBIOS values are returned for all valid v1 list lengths.
        0x2080_0802 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 32 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let mut offset = 0usize;
            let mut final_st = 0u32;
            while offset < n {
                let chunk = (n - offset).min(15);
                let v2 = scratch(124);
                wr(v2, 0, chunk as u32);
                for i in 0..chunk {
                    wr(v2, 4 + i * 8, rd(nested, (offset + i) * 8));
                }
                match g.rm_control(client, object, 0x2080_0810, v2) {
                    Ok(0) => {
                        for i in 0..chunk {
                            wr(nested, (offset + i) * 8 + 4, rd(v2, 4 + i * 8 + 4));
                        }
                    }
                    Ok(ST_NOT_SUPPORTED) | Err(_) if offset == 0 => return None,
                    r => {
                        final_st = status(r);
                        break;
                    }
                }
                offset += chunk;
            }
            wr(top, 28, final_st);
            trace(
                b"control BIOS_GET_INFO (object, count, status)\0",
                object,
                n as u32,
                final_st,
                0,
            );
            return Some(0);
        }
        // NV2080_CTRL_CMD_BUS_GET_INFO: its list is behind a user pointer (nested); GSP-RM gets BUS_GET_INFO_V2
        // (0x20801823: count, 52 inline { index, data }; 420 bytes) so PCIe link/bus facts come from the live GPU.
        0x2080_1802 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 52 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(420);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = g.rm_control(client, object, 0x2080_1823, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            match r {
                Ok(ST_NOT_SUPPORTED) | Err(_) => return None,
                Ok(st) => {
                    wr(top, 28, st);
                    trace(
                        b"control BUS_GET_INFO (object, count, status)\0",
                        object,
                        n as u32,
                        st,
                        0,
                    );
                    return Some(0);
                }
            }
        }
        // NV2080_CTRL_CMD_GR_GET_INFO: its list is behind a user pointer (nested); GSP-RM gets GR_GET_INFO_V2
        // (0x20801228: count, 58 inline { index, data }, route info at +472; 488 bytes)
        0x2080_1201 if params.len() >= 32 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 58 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(488);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            fw::copy(&mut v2[472..488], &params[16..32]);
            let r = g.rm_control(client, object, 0x2080_1228, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            trace(
                b"control GR_GET_INFO (object, count, status)\0",
                object,
                n as u32,
                status(r),
                0,
            );
            return Some(0);
        }
        // NV0080_CTRL_CMD_GR_GET_INFO (0x00801104): embedded user pointer `grInfoList` (16 bytes).
        // Translate to inline V2 (`0x00801110` on Device, falling back to `0x20801228` on internal Subdevice).
        0x0080_1104 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 58 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(488);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let mut r = g.rm_control(client, object, 0x0080_1110, v2);
            if r == Ok(ST_NOT_SUPPORTED) {
                let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
                r = g.rm_control(ic, is, 0x2080_1228, v2);
            }
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_GR_GET_CAPS (0x00801102): embedded user pointer `capsTbl` (23 bytes).
        // Translate to inline V2 (`0x00801109` on Device, falling back to `0x20801227` on internal Subdevice).
        0x0080_1102 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n != 23 || nested.len() < 23 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(48);
            let mut r = g.rm_control(client, object, 0x0080_1109, v2);
            if r == Ok(ST_NOT_SUPPORTED) {
                let (ic, is) = (g.mem.info.client, g.mem.info.subdevice);
                r = g.rm_control(ic, is, 0x2080_1227, v2);
            }
            if r == Ok(0) {
                fw::copy(&mut nested[..23], &v2[..23]);
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_FB_GET_CAPS (0x00801301): embedded user pointer `capsTbl` (3 bytes).
        0x0080_1301 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n != 3 || nested.len() < 3 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(3);
            let r = g.rm_control(client, object, 0x0080_1307, v2);
            if r == Ok(0) {
                fw::copy(&mut nested[..3], &v2[..3]);
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_FIFO_GET_CAPS (0x00801701): embedded user pointer `capsTbl` (2 bytes).
        0x0080_1701 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n != 2 || nested.len() < 2 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(2);
            let r = g.rm_control(client, object, 0x0080_1713, v2);
            if r == Ok(0) {
                fw::copy(&mut nested[..2], &v2[..2]);
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV0080_CTRL_CMD_GPU_GET_CLASSLIST (0x00800201): embedded user pointer `classList` (u32[]).
        // When `classList == 0`, userspace is querying `numClasses` only.
        0x0080_0201 if params.len() >= 16 => {
            let ptr_is_null = rd(params, 8) == 0 && rd(params, 12) == 0;
            let cap = rd(params, 0) as usize;
            if !ptr_is_null && (cap == 0 || cap > 200 || nested.len() < cap * 4) {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(804);
            let r = g.rm_control(client, object, 0x0080_0292, v2);
            if r == Ok(0) {
                let total = (rd(v2, 0) as usize).min(200);
                if ptr_is_null {
                    wr(params, 0, total as u32);
                } else {
                    let copy = total.min(cap);
                    fw::copy(&mut nested[..copy * 4], &v2[4..4 + copy * 4]);
                    wr(params, 0, copy as u32);
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_BUS_GET_INFO (0x20801802): embedded user pointer `busInfoList`.
        0x2080_1802 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 52 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(420);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = g.rm_control(client, object, 0x2080_1823, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_FB_GET_INFO (0x20801301): embedded user pointer `fbInfoList`.
        // Translate to inline V2 (`0x20801303`, 1028 bytes) and patch client-VRAM heap stats.
        0x2080_1301 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 128 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(1028);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = g.rm_control(client, object, 0x2080_1303, v2);
            if r == Ok(0) {
                if let Err(st) = patch_fb_info_v2_heap(g, node, m.gpu, v2) {
                    wr(top, 28, st);
                    return Some(0);
                }
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_INFO (0x20800101): embedded user pointer `gpuInfoList`.
        // Translate to inline V2 (`0x20800102`, 564 bytes).
        0x2080_0101 if params.len() >= 16 => {
            let n = rd(params, 0) as usize;
            if n == 0 || n > 0x46 || nested.len() < n * 8 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(564);
            wr(v2, 0, n as u32);
            for i in 0..n {
                wr(v2, 4 + i * 8, rd(nested, i * 8));
            }
            let r = g.rm_control(client, object, 0x2080_0102, v2);
            if r == Ok(0) {
                for i in 0..n {
                    wr(nested, i * 8 + 4, rd(v2, 4 + i * 8 + 4));
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_ENGINES (0x20800123): embedded user pointer `engineList` (u32[]).
        // Translate to inline V2 (`0x20800170`, 340 bytes) + kernel_view().
        // When `engineList == 0`, userspace is querying `engineCount` only.
        0x2080_0123 if params.len() >= 16 => {
            let ptr_is_null = rd(params, 8) == 0 && rd(params, 12) == 0;
            let cap = rd(params, 0) as usize;
            if !ptr_is_null && (cap == 0 || cap > 0x54 || nested.len() < cap * 4) {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let v2 = scratch(340);
            let r = g.rm_control(client, object, 0x2080_0170, v2);
            if r == Ok(0) {
                objs::kernel_view(g, 0x2080_0170, v2);
                let total = (rd(v2, 0) as usize).min(0x54);
                if ptr_is_null {
                    wr(params, 0, total as u32);
                } else {
                    let copy = total.min(cap);
                    fw::copy(&mut nested[..copy * 4], &v2[4..4 + copy * 4]);
                    wr(params, 0, copy as u32);
                }
            }
            wr(top, 28, status(r));
            return Some(0);
        }
        // NV2080_CTRL_CMD_GPU_GET_ENGINE_CLASSLIST (0x20800124): embedded user pointer `classList`.
        // Never forward raw userspace pointers to GSP-RM; answer via kernel-side fallback.
        0x2080_0124 => return None,
        // NV2080_CTRL_CMD_CE_GET_CAPS_V2 (0x20802a03, 8 bytes): kernel-side RM control in 580.126.09
        // (`subdeviceCtrlCmdCeGetCapsV2_VF`). Derive from GSP-RM's `0x20802a0a` (`CE_GET_ALL_CAPS`)
        // shaped through `objs::kernel_view`.
        0x2080_2a03 if params.len() >= 6 => {
            let eng = rd(params, 0);
            if !(9..19).contains(&eng) {
                params[4] = 0;
                params[5] = 0;
                wr(top, 28, ST_NOT_SUPPORTED);
                return Some(0);
            }
            let idx = (eng - 9) as usize;
            let v2 = scratch(0x88);
            let r = g.rm_control(client, object, 0x2080_2a0a, v2);
            if r == Ok(0) {
                objs::kernel_view(g, 0x2080_2a0a, v2);
                let present = u64::from(rd(v2, 0x80)) | u64::from(rd(v2, 0x84)) << 32;
                if present & (1u64 << idx) != 0 {
                    params[4] = v2[2 * idx];
                    params[5] = v2[2 * idx + 1];
                    wr(top, 28, 0);
                } else {
                    params[4] = 0;
                    params[5] = 0;
                    wr(top, 28, ST_NOT_SUPPORTED);
                }
            } else {
                wr(top, 28, status(r));
            }
            return Some(0);
        }
        0xa06c_0103 if params.len() >= 8 => {
            let written_us = u64::from(rd(params, 0)) | (u64::from(rd(params, 4)) << 32);
            let p = scratch(8);
            fw::copy(p, &params[..8]);
            match g.rm_control_staged(client, object, cmd, p) {
                Ok(ST_NOT_SUPPORTED) => return None,
                r @ Err(_) => {
                    if is_ga10x_ambiguous_staged(r) {
                        node.gpu_nice.invalidate_tsg_timeslice_by_obj(
                            client,
                            object,
                            Some(written_us),
                        );
                    }
                    return None;
                }
                Ok(st) => {
                    if st == 0 {
                        node.gpu_nice
                            .reconcile_direct_timeslice_write(client, object, written_us);
                        crate::rmapi_node::drain_gpu_nice_sync_node(node);
                    } else if is_ga10x_ambiguous_staged(Ok(st)) {
                        node.gpu_nice.invalidate_tsg_timeslice_by_obj(
                            client,
                            object,
                            Some(written_us),
                        );
                    }
                    wr(top, 28, st);
                    return Some(0);
                }
            }
        }
        0xa06c_0107 | 0xa06f_0109 if params.len() >= 4 => {
            let req_level = rd(params, 0);
            if req_level > 2 {
                wr(top, 28, ST_INVALID_ARGUMENT);
                return Some(0);
            }
            let can_unpriv_high = crate::rmapi_node::on_can_unpriv_high_interleave(&node.gpu_nice);
            let eff_level = crate::rmapi_node::on_interleave_request(
                &mut node.gpu_nice,
                client,
                object,
                req_level,
                has_nice_cap,
            )
            .unwrap_or(req_level);
            if !has_nice_cap && (eff_level != 2 || !can_unpriv_high) {
                wr(top, 28, ST_INSUFFICIENT_PERMISSIONS);
                return Some(0);
            }
            let p = scratch(4);
            wr(p, 0, eff_level);
            let eff_lvl = nv_rs_core::gpu_nice::InterleaveLevel::from_u32(eff_level);
            match g.rm_control_staged(client, object, cmd, p) {
                Ok(ST_NOT_SUPPORTED) => return None,
                r @ Err(_) => {
                    if is_ga10x_ambiguous_staged(r) {
                        node.gpu_nice.invalidate_tsg_by_obj(client, object, eff_lvl);
                    }
                    return None;
                }
                Ok(st) => {
                    if st == 0 {
                        if let Some(lvl) = eff_lvl {
                            node.gpu_nice
                                .reconcile_direct_interleave_write(client, object, lvl);
                        }
                        crate::rmapi_node::drain_gpu_nice_sync_node(node);
                    } else if is_ga10x_ambiguous_staged(Ok(st)) {
                        node.gpu_nice.invalidate_tsg_by_obj(client, object, eff_lvl);
                    }
                    wr(top, 28, st);
                    return Some(0);
                }
            }
        }
        0x2080_1210 if params.len() >= 32 => {
            let flags = rd(params, 0);
            let h_channel = rd(params, 4);
            let gfxp_mode = rd(params, 8);
            let cilp_mode = rd(params, 12);
            let p = scratch(32);
            fw::copy(p, &params[..32]);
            let r = g.rm_control_staged(client, object, cmd, p);
            match r {
                Ok(ST_NOT_SUPPORTED) => return None,
                Err(_) => {
                    if is_ga10x_ambiguous_staged(r) {
                        use nv_rs_core::gpu_nice::ChannelModeWriteResult;
                        let gfx_res = ((flags & 2) != 0).then_some(ChannelModeWriteResult::Unknown);
                        let compute_res =
                            ((flags & 1) != 0).then_some(ChannelModeWriteResult::Unknown);
                        node.gpu_nice.record_channel_preempt_result(
                            client,
                            h_channel,
                            gfx_res,
                            compute_res,
                        );
                    }
                    return None;
                }
                Ok(st) => {
                    if st == 0 {
                        fw::copy(&mut params[..32], p);
                        let (obs_gfx, obs_compute) =
                            nv_rs_core::gpu_nice::direct_ctxsw_preempt_observation(
                                flags, gfxp_mode, cilp_mode,
                            );
                        node.gpu_nice.observe_channel_preempt_ioctl(
                            client,
                            h_channel,
                            obs_gfx,
                            obs_compute,
                        );
                    } else if is_ga10x_ambiguous_staged(Ok(st)) {
                        use nv_rs_core::gpu_nice::ChannelModeWriteResult;
                        let gfx_res = ((flags & 2) != 0).then_some(ChannelModeWriteResult::Unknown);
                        let compute_res =
                            ((flags & 1) != 0).then_some(ChannelModeWriteResult::Unknown);
                        node.gpu_nice.record_channel_preempt_result(
                            client,
                            h_channel,
                            gfx_res,
                            compute_res,
                        );
                    }
                    wr(top, 28, st);
                    return Some(0);
                }
            }
        }
        _ => {}
    }
    if !nested.is_empty()
        || matches!(
            cmd,
            0x0080_1102 | 0x0080_1301 | 0x0080_1401 | 0x0080_1701 | 0x0080_1801 | 0x2080_2a01
        )
    {
        trace(
            b"control with user pointers: nvdriver's (object, command)\0",
            object,
            cmd,
            0,
            0,
        );
        return None; // other controls with user pointers: nvdriver's own
    }
    let r = g.rm_control_with_copyback(client, object, cmd, params);
    trace(
        b"control -> GSP-RM (object, command, size, status)\0",
        object,
        cmd,
        params.len() as u32,
        err(r.map(|(st, _)| st)),
    );
    // Only fall back to nvdriver's native server when GSP-RM explicitly reports NOT_SUPPORTED
    // (or a transport error occurs); return real GSP-RM status codes (e.g. INVALID_ARGUMENT) directly.
    let copied_back = match r {
        Ok((0, copied_back)) => copied_back,
        Ok((ST_NOT_SUPPORTED, _)) | Err(_) => return None,
        Ok((st, _)) => {
            wr(top, 28, st);
            return Some(0);
        }
    };
    if cmd == 0x2080_0170 || cmd == 0x2080_2a0a {
        // answers NVIDIA's kernel side shapes from GSP-RM's (the engines it exposes, CE roles)
        objs::kernel_view(g, cmd, params);
    } else if cmd == 0x2080_1303 && params.len() >= 4 {
        // NV2080_CTRL_CMD_FB_GET_INFO_V2: client VRAM lives in the kernel-side heap, so
        // HEAP_SIZE (0x09), LARGEST_FREE_REGION_SIZE_KB (0x12), and HEAP_FREE (0x16)
        // must come from `Node`'s VRAM allocator.
        if let Err(st) = patch_fb_info_v2_heap(g, node, m.gpu, params) {
            wr(top, 28, st);
            return Some(0);
        }
    } else if copied_back
        && matches!(
            cmd,
            0x2080_0513 | 0x2080_8546 | 0x2080_9004 | 0x2080_a097 | 0x2080_a613 | 0x2080_a61f
        )
    {
        sync_hwmon_from_gsp_reply(node, m.gpu, cmd, params);
    }
    // Zero-extra-RPC hwmon mirroring: forward any telemetry reply already fetched by NVML
    // (only when GSP-RM actually copied reply bytes back into `params`).
    if copied_back {
        use nv_rs_core::gpu::hwmon_telemetry as ht;
        if cmd == ht::CMD_THERMAL_CHANNEL_GET_INFO {
            if let Some(ch) = ht::parse_thermal_channel_info(params) {
                g.record_hwmon_therm_ch(ch);
            }
        }
        let mut sample = ht::HwmonSample::default();
        if ht::mirror_control_reply(cmd, params, g.primary_hwmon_therm_ch(), &mut sample) {
            #[cfg(not(test))]
            unsafe {
                nv_rs_hwmon_update_sample(m.gpu, &sample);
            }
            let _ = (m.gpu, sample);
        }
    }
    wr(top, 28, 0);
    Some(0)
}

/// `NV2080_CTRL_CMD_GPU_GET_PIDS`: the processes whose clients hold the asked object on this GPU
/// (`gpuGetProcWithObject_IMPL`). The mirrors are the objects user clients have on it: a subdevice for
/// `NV20_SUBDEVICE_0`, else an object of the asked class under one of the GPU's channels (a `ChannelDescendant`).
#[inline(never)]
fn get_pids(node: &Node, gpu: u32, params: &mut [u8]) -> u32 {
    let query = match pi::pid_query(params) {
        Ok(q) => q,
        Err(st) => return st.0,
    };
    let mut count = 0;
    let mirrors = table();
    for m in mirrors.iter() {
        if !m.used || m.gpu != gpu {
            continue;
        }
        let holds = match query {
            pi::PidQuery::Subdevice => m.class == 0x2080,
            pi::PidQuery::ChannelObject(class) => {
                m.class == class
                    && mirrors.iter().any(|p| {
                        p.used
                            && p.client == m.client
                            && p.object == m.parent
                            && is_gsp_channel_class(p.class)
                    })
            }
            pi::PidQuery::Nothing => false,
        };
        if holds {
            let pid = node.server.client_pid(m.client).unwrap_or(0);
            count = pi::pids_add(params, count, pid);
            if count == pi::GET_PIDS_MAX {
                break;
            }
        }
    }
    pi::pids_finish(params, count);
    0
}

/// `NV2080_CTRL_CMD_GPU_GET_PID_INFO`: the video memory the clients of the asked processes hold on this GPU
/// (`gpuFindClientInfoWithPidIterator_IMPL`, `_gpuCollectMemInfo`), from `Node`'s memory objects.
#[inline(never)]
fn get_pid_info(node: &mut Node, gpu: u32, params: &mut [u8]) -> u32 {
    let count = match pi::pid_info_begin(params) {
        Ok(n) => n,
        Err(st) => return st.0,
    };
    let server = &node.server;
    let r = node
        .classes
        .memory
        .video_usage(gpu, |client, bytes, share| {
            let pid = server.client_pid(client).unwrap_or(0);
            pi::pid_info_add(params, count, pid, bytes, share);
        });
    match r {
        Ok(()) => 0,
        Err(st) => st.0,
    }
}

/// Mirrors live GSP-RM thermal, power, clock, utilization, and limit replies into `GpuFacts`
/// and Linux `/sys/class/hwmon` without issuing extra RPCs. Publishes ONLY the fields decoded
/// from the current reply via a field-masked `HwmonSample` so partial replies (such as clocks)
/// never republish stale cached fields or touch unrelated hwmon sensors.
#[inline(never)]
fn sync_hwmon_from_gsp_reply(node: &mut Node, gpu_id: u32, cmd: u32, params: &[u8]) {
    use nv_rs_core::gpu::hwmon_telemetry as ht;
    use nv_rs_core::rmapi::nvml_ctrl;
    let mut sample = ht::HwmonSample::default();
    match cmd {
        0x2080_a61f => {
            if let Some(mw) = nvml_ctrl::parse_pmgr_pwr_limit_mw(params) {
                sample.power_cap_uw = u64::from(mw) * 1000;
                sample.valid_mask |= ht::VALID_POWER_CAP;
            }
        }
        0x2080_8546 => {
            if let Some((ev, temp_c)) = nvml_ctrl::parse_thermal_event_temp_c(params) {
                match ev {
                    0x0d => {
                        sample.temp_max_mc = (temp_c as i32).saturating_mul(1000);
                        sample.valid_mask |= ht::VALID_TEMP_MAX;
                    }
                    0x16 => {
                        sample.temp_crit_mc = (temp_c as i32).saturating_mul(1000);
                        sample.valid_mask |= ht::VALID_TEMP_CRIT;
                    }
                    _ => {}
                }
            }
        }
        0x2080_0513 => {
            if let Some(c) = nvml_ctrl::parse_thermal_system_execute_v2_temp_c(params) {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.temp_celsius = c as i32;
                }
                if (1..=150).contains(&c) {
                    sample.temp_mc = (c as i32) * 1000;
                    sample.valid_mask |= ht::VALID_TEMP;
                }
            }
        }
        0x2080_a613 => {
            if let Some(mw) = nvml_ctrl::parse_pmgr_pwr_monitor_mw(params) {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_power_mw = mw;
                }
                if mw > 0 {
                    sample.power_uw = u64::from(mw) * 1000;
                    sample.valid_mask |= ht::VALID_POWER;
                }
            }
        }
        0x2080_9004 => {
            let (gpc, mclk) = nvml_ctrl::parse_clk_info_v2_khz(params);
            if let Some(khz) = gpc {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_gpc_khz = khz;
                }
                if khz >= 1000 {
                    sample.gpc_mhz = khz / 1000;
                    sample.valid_mask |= ht::VALID_GPC_CLK;
                }
            }
            if let Some(khz) = mclk {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_mclk_khz = khz;
                }
                if khz >= 1000 {
                    sample.mem_mhz = khz / 1000;
                    sample.valid_mask |= ht::VALID_MEM_CLK;
                }
            }
        }
        0x2080_a097 => {
            let (gpu_pct, mem_pct) = nvml_ctrl::parse_perf_util_v2_pct(params);
            if let Some(pct) = gpu_pct {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_gpu_util_pct = pct;
                }
                sample.gpu_util_pct = pct.min(100);
                sample.valid_mask |= ht::VALID_GPU_UTIL;
            }
            if let Some(pct) = mem_pct {
                if let Some(f) = node.gpus.facts_mut(gpu_id) {
                    f.live_mem_util_pct = pct;
                }
                sample.mem_util_pct = pct.min(100);
                sample.valid_mask |= ht::VALID_MEM_UTIL;
            }
        }
        _ => {}
    }
    if sample.valid_mask != 0 {
        #[cfg(not(test))]
        unsafe {
            nv_rs_hwmon_update_sample(gpu_id, &sample);
        }
        let _ = (gpu_id, sample);
    }
}

/// Overrides client-VRAM indices (`RAM_SIZE` 0x08 when capped, `HEAP_SIZE` 0x09,
/// `LARGEST_FREE_REGION_SIZE_KB` 0x12, `HEAP_FREE` 0x16) in a `0x2080_1303`
/// (`NV2080_CTRL_CMD_FB_GET_INFO_V2`) reply using the kernel-side client heap
/// `[heap_base, client_last]`, effective `vram_limit_bytes`, and `Node`'s live video-memory accounting.
#[inline(never)]
fn patch_fb_info_v2_heap(
    g: &Ga10xGpu,
    node: &mut Node,
    gpu_id: u32,
    params: &mut [u8],
) -> Result<(), u32> {
    let count = (rd(params, 0) as usize).min(128);
    if params.len() < 4 + count * 8 {
        return Ok(());
    }
    let mut needs_ram = false;
    let mut needs_total = false;
    let mut needs_free = false;
    let mut needs_largest_free = false;
    for i in 0..count {
        match rd(params, 4 + i * 8) {
            0x08 if g.mem.vram_limit_bytes != 0 => needs_ram = true,
            0x09 => needs_total = true,
            0x12 => needs_largest_free = true,
            0x16 => needs_free = true,
            _ => {}
        }
    }
    if !needs_ram && !needs_total && !needs_free && !needs_largest_free {
        return Ok(());
    }
    let region = nv_rs_core::rmapi::memory::Extent {
        base: g.mem.info.heap_base,
        last: g.mem.client_last,
    };
    let total = if region.base <= region.last {
        region.last.saturating_sub(region.base).saturating_add(1)
    } else {
        0
    };
    let (free, largest_free) = if needs_free || needs_largest_free {
        let (used, largest_free) = node
            .classes
            .memory
            .video_heap_stats(gpu_id, region)
            .map_err(|st| st.0)?;
        (total.saturating_sub(used), largest_free)
    } else {
        (0, 0)
    };
    nv_rs_core::rmapi::gpu::patch_fb_info_v2_gsp_reply(
        params,
        g.mem.vram_limit_bytes,
        total,
        free,
        largest_free,
    );
    Ok(())
}

/// After a successful native execution: device / subdevice allocations and frees mirrored into GSP-RM, and the
/// GSP-RM objects of a GA10x GPU given their kernel-side parts. A GSP-RM failure is returned in the escape's status.
#[inline(never)]
pub(crate) fn post(
    node: &mut Node,
    os: &mut dyn nv_rs_core::rmapi::memory::OsMemory,
    escape: u32,
    top: &mut [u8],
    params: &mut [u8],
    owner: u64,
    value: i32,
) {
    if value != 0 {
        return;
    }
    match escape {
        0x2b if top.len() >= 0x20 => {
            let st_off = if top.len() >= 0x30 { 40 } else { 28 };
            if rd(top, st_off) != 0 {
                return;
            }
            let (client, parent, object, class) = (rd(top, 0), rd(top, 4), rd(top, 8), rd(top, 12));
            if let Some(st) = post_alloc(node, client, parent, object, class, params, owner) {
                if st != 0 {
                    node.drop_failed_alloc(os, owner, client, object);
                    wr(top, st_off, st);
                }
            }
        }
        0x34 if top.len() >= 28 => {
            if rd(top, 24) != 0 {
                return;
            }
            let (dst_client, dst_parent, dst_object, src_client, src_object, flags) = (
                rd(top, 0),
                rd(top, 4),
                rd(top, 8),
                rd(top, 12),
                rd(top, 16),
                rd(top, 20),
            );
            let Some(src) = find(src_client, src_object) else {
                return;
            };
            if let Some(par) = find(dst_client, dst_parent) {
                if src.gpu != par.gpu {
                    node.drop_failed_alloc(os, owner, dst_client, dst_object);
                    wr(top, 24, ST_INVALID_ARGUMENT);
                    return;
                }
            }
            let Some(g) = ga10x::get(src.gpu) else {
                node.drop_failed_alloc(os, owner, dst_client, dst_object);
                wr(top, 24, ST_INVALID_STATE);
                return;
            };
            if !ensure_client(g, dst_client, owner) {
                node.drop_failed_alloc(os, owner, dst_client, dst_object);
                wr(top, 24, ST_INVALID_STATE);
                return;
            }
            let r = g.rm_dup_object(
                dst_client, dst_parent, dst_object, src_client, src_object, flags,
            );
            trace(
                b"dup (dst_client, dst_object, src_class, status)\0",
                dst_client,
                dst_object,
                src.class,
                err(r),
            );
            if r != Ok(0) {
                node.drop_failed_alloc(os, owner, dst_client, dst_object);
                wr(top, 24, status(r));
                return;
            }
            let m = Mirror {
                used: true,
                gpu: src.gpu,
                owner,
                client: dst_client,
                parent: dst_parent,
                object: dst_object,
                class: src.class,
            };
            if let Err(st) = record(g, m) {
                let _ = g.rm_free(dst_client, dst_parent, dst_object);
                node.drop_failed_alloc(os, owner, dst_client, dst_object);
                wr(top, 24, st);
                return;
            }
            if src.class == 0x90f1
                && objs::vas_dup(g, src_client, src_object, dst_client, dst_object).is_err()
            {
                let _ = g.rm_free(dst_client, dst_parent, dst_object);
                drop_subtree(&mut node.gpu_nice, None, src.gpu, dst_client, dst_object);
                node.drop_failed_alloc(os, owner, dst_client, dst_object);
                wr(top, 24, ST_NO_MEMORY);
            }
        }
        0x57 if top.len() >= 0x3c => {
            // NV_ESC_RM_MAP_MEMORY_DMA (NVOS46_PARAMETERS, 64 bytes):
            // Mirror GPU page-table entries into GA10x's kernel-managed VA space (used by
            // non-UVM RM clients such as NVENC/NVDEC and Vulkan).
            if rd(top, 0x38) != 0 {
                trace(
                    b"map memory DMA native err (client, dma, handle, status)\0",
                    rd(top, 0),
                    rd(top, 8),
                    rd(top, 12),
                    rd(top, 0x38),
                );
                return;
            }
            if let Some(st) = post_map_memory_dma(node, top) {
                if st != 0 {
                    trace(
                        b"map memory DMA post err (client, dma, handle, status)\0",
                        rd(top, 0),
                        rd(top, 8),
                        rd(top, 12),
                        st,
                    );
                    wr(top, 0x38, st);
                }
            }
        }
        0x58 if top.len() >= 0x2c => {
            // NV_ESC_RM_UNMAP_MEMORY_DMA (NVOS47_PARAMETERS, 48 bytes)
            if rd(top, 0x28) != 0 {
                return;
            }
            post_unmap_memory_dma(node, top);
        }
        0x29 if top.len() >= 16 => {
            if rd(top, 12) != 0 {
                return;
            }
            let (root, parent, object) = (rd(top, 0), rd(top, 4), rd(top, 8));
            if object == root {
                free_client(&mut node.gpu_nice, root);
            } else if let Some(m) = find(root, object) {
                match ga10x::get(m.gpu) {
                    Some(g) => {
                        let r = g.rm_free(root, parent, object);
                        trace(
                            b"free (client, object, class, status)\0",
                            root,
                            object,
                            m.class,
                            err(r),
                        );
                        // kernel-side state (and memory) goes only once GSP-RM freed the object; after a failure
                        // GSP-RM may still use it, so that stays (a leak, not a reuse)
                        drop_subtree(
                            &mut node.gpu_nice,
                            if r == Ok(0) { Some(g) } else { None },
                            m.gpu,
                            root,
                            object,
                        );
                    }
                    None => drop_subtree(&mut node.gpu_nice, None, m.gpu, root, object),
                }
            }
        }
        0x2a => {
            // NV_SEMAPHORE_SURFACE_CTRL_CMD_BIND_CHANNEL (0x00da_0002): arm non-stall engine
            // interrupts on the channel's GA10x GPU when notifyIndices are bound.
            if top.len() >= 32
                && rd(top, 8) == 0x00da_0002
                && rd(top, 28) == 0
                && params.len() >= 8
                && rd(params, 4) > 0
            {
                let client = rd(top, 0);
                let h_channel = rd(params, 0);
                if let Some(ch) = find(client, h_channel) {
                    if let Some(g) = ga10x::get(ch.gpu) {
                        crate::ga10x_events::arm(g);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The classes that live in GSP-RM on Turing–Blackwell GPUs (nvdriver keeps a placeholder for the handle).
fn gsp_only(class: u32) -> bool {
    matches!(class, 0xa06c | 0x9067 | 0x9072 | 0x2081 | 0x9096)
        || is_gsp_channel_class(class)
        || is_gsp_gr_class(class)
        || is_gsp_copy_class(class)
        || is_gsp_media_class(class)
}

/// The mirror of an allocation; `Some(status)` when it concerned a GA10x GPU (non-zero: the escape fails).
#[inline(never)]
fn post_alloc(
    node: &mut Node,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    params: &mut [u8],
    owner: u64,
) -> Option<u32> {
    let mirror = |gpu: u32| Mirror {
        used: true,
        gpu,
        owner,
        client,
        parent,
        object,
        class,
    };
    match class {
        0x80 => {
            let gpu = node.classes.find(client, object)?.gpu_id;
            let g = ga10x::get(gpu)?;
            if !ensure_client(g, client, owner) {
                return Some(ST_INVALID_STATE);
            }
            // NV0080_ALLOC_PARAMETERS (56 bytes): GSP-RM has one device (deviceId = 0).
            // Preserve hClientShare when it refers to this client or another client already
            // mirrored on this GPU (e.g. NVENC/NVDEC self-share `hClientShare == client` for
            // a per-device default VA space, matching `deviceConstruct_IMPL`).
            let p = scratch(56);
            fw::copy(p, params);
            wr(p, 0, 0);
            let h_share = rd(p, 4);
            if h_share != 0
                && h_share != client
                && !find(h_share, h_share).is_some_and(|m| m.gpu == gpu)
            {
                wr(p, 4, 0);
            }
            let (h_tgt_cli, h_tgt_dev) = (rd(p, 8), rd(p, 12));
            if h_tgt_cli != 0 && !find(h_tgt_cli, h_tgt_dev).is_some_and(|m| m.gpu == gpu) {
                wr(p, 8, 0);
                wr(p, 12, 0);
            }
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc device (client, hClientShare, flags, vaMode)\0",
                client,
                rd(params, 4),
                rd(params, 16),
                rd(params, 48),
            );
            trace(
                b"alloc device (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            Some(record(g, mirror(gpu)).err().unwrap_or(0))
        }
        0x2080 => {
            let dev = find(client, parent)?;
            let g = ga10x::get(dev.gpu)?;
            let p = scratch(4); // NV2080_ALLOC_PARAMETERS: subDeviceId 0
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc subdevice (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            Some(record(g, mirror(dev.gpu)).err().unwrap_or(0))
        }
        // FERMI_VASPACE_A: forwarded with the user's parameters (NV_VASPACE_ALLOCATION_PARAMETERS, 0x38 bytes). One
        // UVM will own (flags IS_EXTERNALLY_OWNED 0x8) gets its page directory from UVM later
        // (NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY); any other gets the kernel side's, with GSP-RM's reserved range.
        0x90f1 => {
            let par = find(client, parent)?;
            let g = ga10x::get(par.gpu)?;
            let p = scratch(0x38);
            let n = params.len().min(0x38);
            fw::copy(&mut p[..n], &params[..n]);
            let flags = rd(p, 4);
            let r = g.rm_alloc(client, parent, object, class, p);
            trace(
                b"alloc VA space (client, object, flags, status)\0",
                client,
                object,
                flags,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            if let Err(st) = record(g, mirror(par.gpu)) {
                return Some(st);
            }
            if flags & 0x8 == 0 {
                let k = objs::vas_kernel_side(g, client, object);
                trace(
                    b"VA space directories (object, root, status)\0",
                    object,
                    k.map_or(0, |(_, root)| (root >> 12) as u32),
                    err(k.map(|(st, _)| st)),
                    0,
                );
                if k.map(|(st, _)| st) != Ok(0) {
                    // both go: GSP-RM's object and the mirror
                    let _ = g.rm_free(client, parent, object);
                    drop_subtree(&mut node.gpu_nice, Some(g), par.gpu, client, object);
                    return Some(status(k.map(|(st, _)| st)).max(ST_INVALID_STATE));
                }
            }
            Some(0)
        }
        // Channel group, context share, channel, compute/3D/2D/I2M, copy, SW display, and video/media objects: GSP-RM's, with the kernel-side parts.
        c if matches!(c, 0xa06c | 0x9067 | 0x9072)
            || is_gsp_channel_class(c)
            || is_gsp_gr_class(c)
            || is_gsp_copy_class(c)
            || is_gsp_media_class(c) =>
        {
            let Some(par) = find(client, parent) else {
                // a GSP-RM placeholder without a GSP-RM parent: refuse it rather than leave a handle with no object
                return node
                    .classes
                    .find(client, object)
                    .filter(|e| ga10x::is_ga10x(e.gpu_id))
                    .map(|_| ST_INVALID_STATE);
            };
            let g = ga10x::get(par.gpu)?;
            let len = params.len().min(0x400);
            let p = scratch(len);
            fw::copy(p, &params[..len]);
            let r = if class == 0xa06c {
                objs::tsg_alloc(g, client, parent, object, p)
            } else if class == 0x9067 {
                objs::ctxshare_alloc(g, client, parent, object, p)
            } else if is_gsp_channel_class(class) {
                channel(node, g, client, parent, object, class, p)
            } else if is_gsp_gr_class(class) {
                match subdevice_of(client, par.gpu) {
                    Some(sub) => objs::gr_object_alloc(g, client, sub, parent, object, class, p),
                    None => Ok(ST_INVALID_STATE),
                }
            } else if is_gsp_media_class(class) {
                match subdevice_of(client, par.gpu) {
                    Some(sub) => objs::media_object_alloc(g, client, sub, parent, object, class, p),
                    None => Ok(ST_INVALID_STATE),
                }
            } else {
                g.rm_alloc(client, parent, object, class, p)
            };
            trace(
                b"alloc (client, object, class, status)\0",
                client,
                object,
                class,
                err(r),
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            // back to the caller: the context share's subcontext id, a channel's ChID only (the kernel-side fields
            // of NV_CHANNEL_ALLOC_PARAMS stay ours, as with NVIDIA's kernel side)
            if is_gsp_channel_class(class) {
                wr(params, 0x84, rd(p, 0x84));
            } else if class == 0x9067 {
                wr(params, 8, rd(p, 8));
            }
            if let Err(st) = record(g, mirror(par.gpu)) {
                return Some(st);
            }
            if class == 0xa06c {
                let eng_type = if params.len() >= 16 {
                    rd(params, 12)
                } else {
                    1
                };
                if let Some(policy) =
                    crate::rmapi_node::on_tsg_alloc(node, par.gpu, client, object, eng_type)
                {
                    // GFXP and CILP need preemption context buffers that gr_object_alloc never promotes (CUDA
                    // gets MAIN, PM, PATCH); with them set, GSP-RM refused the group's next compute object with
                    // NV_ERR_INSUFFICIENT_RESOURCES and every CUDA context failed on a TU104.
                    node.gpu_nice
                        .set_tsg_channel_preempt_supported(client, object, false);
                    let (sched_outcome, _, _) =
                        apply_tsg_policy_ga10x(g, client, object, &policy, true, false, false);
                    if sched_outcome == nv_rs_core::gpu_nice::SchedSyncOutcome::Applied {
                        node.gpu_nice.confirm_tsg_applied(client, object, policy);
                    } else if sched_outcome
                        == nv_rs_core::gpu_nice::SchedSyncOutcome::PartialUnknown
                    {
                        node.gpu_nice
                            .mark_tsg_partial_unknown(client, object, policy);
                    } else {
                        node.gpu_nice.mark_tsg_needs_sync(client, object);
                    }
                }
            } else if is_gsp_channel_class(class) && par.class == 0xa06c {
                let _ = crate::rmapi_node::on_channel_alloc(
                    &mut node.gpu_nice,
                    client,
                    parent,
                    object,
                    false,
                );
            } else if is_gsp_gr_class(class) {
                if let Some(tsg) = g.objs.channel_tsg(client, parent) {
                    if tsg != 0 {
                        let is_compute = (class & 0xff) == 0xc0;
                        if let Some((subdev, _, _)) = node
                            .gpu_nice
                            .attach_gr_object(client, tsg, parent, is_compute)
                        {
                            if subdev == 0
                                || (!node.classes.find(client, subdev).is_some_and(|e| {
                                    e.kind == nv_rs_core::rmapi::gpu::Kind::Subdevice
                                        && e.gpu_id == par.gpu
                                }) && !is_live_subdevice(client, par.gpu, subdev))
                            {
                                let resolved = node
                                    .classes
                                    .first_subdevice_for_gpu(client, Some(par.gpu))
                                    .or_else(|| subdevice_of(client, par.gpu))
                                    .filter(|&s| s != 0)
                                    .unwrap_or(0);
                                node.gpu_nice.set_tsg_subdevice(client, tsg, resolved);
                            }
                        }
                    }
                }
            }
            Some(0)
        }
        // Events (NV01_EVENT / NV01_EVENT_OS_EVENT) and the debugger (GT200_DEBUGGER) below GSP-RM objects:
        // forwarded as NVIDIA's kernel side does (an event's OS-event pointer stays kernel-side: data 0).
        // `NV01_EVENT` (0x05) names its concrete event class (typically 0x79) in `params[8..12]`, just as
        // `rmapiFixupAllocParams` resolves before dispatching to GSP-RM. An event GSP-RM refuses keeps
        // nvdriver's own answer.
        0x05 | 0x79 | 0x83de => {
            let is_event = class != 0x83de;
            let eff_class = if class == 0x05 && params.len() >= 12 {
                let inner = rd(params, 8);
                if inner != 0 {
                    inner
                } else {
                    0x79
                }
            } else {
                class
            };
            let par = find(client, parent)?;
            let g = ga10x::get(par.gpu)?;
            // a non-stall event on the subdevice (GR0, CE..): the GPU's interrupts go on
            if is_event && par.class == 0x2080 && rd(params, 12) & 0x0800_0000 != 0 {
                crate::ga10x_events::arm(g);
            }
            let len = params.len().min(0x400);
            let p = scratch(len);
            fw::copy(p, &params[..len]);
            if is_event && len >= 0x18 {
                if rd(p, 4) == 0 {
                    wr(p, 4, parent);
                }
                wr(p, 0x10, 0);
                wr(p, 0x14, 0);
            }
            let r = g.rm_alloc(client, parent, object, eff_class, p);
            trace(
                b"alloc event / debugger (client, object, class, status)\0",
                client,
                object,
                eff_class,
                err(r),
            );
            if r != Ok(0) {
                return Some(if is_event { 0 } else { status(r) });
            }
            Some(
                record(
                    g,
                    Mirror {
                        class: eff_class,
                        ..mirror(par.gpu)
                    },
                )
                .err()
                .unwrap_or(0),
            )
        }
        // pure GSP-side objects below a mirrored subdevice: NV2081_BINAPI, GF100_ZBC_CLEAR
        0x2081 | 0x9096 => {
            let sub = find(client, parent)?;
            let g = ga10x::get(sub.gpu)?;
            let p = scratch(params.len().min(256));
            fw::copy(p, params);
            let r = g.rm_alloc(client, parent, object, class, p);
            if r != Ok(0) {
                return Some(status(r));
            }
            Some(record(g, mirror(sub.gpu)).err().unwrap_or(0))
        }
        c if gsp_only(c) => None,
        _ => None,
    }
}

/// Before nvdriver frees `client`'s object `object` (not a GSP-RM one): a GA10x channel that uses it as USERD or
/// error notifier is freed first, in GSP-RM and here, as stock RM frees a channel with its error notifier
/// (`refAddDependant`): GSP-RM must never keep the address of frames that go back to the allocator. `Some(status)`:
/// GSP-RM refused a channel's free; the free of the memory fails with it, and its frames stay. Only on the GPUs where
/// the caller (`owner`, the file) owns `client`: this runs before nvdriver's own checks, so another file's client is
/// left to them.
#[inline(never)]
fn free_memory_users(
    gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable,
    client: u32,
    owner: u64,
    object: u32,
) -> Option<u32> {
    let mut gpus = [u32::MAX; 8];
    let mut n = 0;
    for m in table().iter() {
        if m.used
            && m.class == CLASS_ROOT
            && m.client == client
            && m.owner == owner
            && n < gpus.len()
        {
            gpus[n] = m.gpu;
            n += 1;
        }
    }
    for &gpu in &gpus[..n] {
        let Some(g) = ga10x::get(gpu) else { continue };
        while let Some((chan, tsg)) = objs::channel_using_memory(g, client, object) {
            let r = g.rm_free(client, tsg, chan);
            trace(
                b"free channel before its memory (channel, memory, status)\0",
                chan,
                object,
                err(r),
                0,
            );
            if r != Ok(0) {
                return Some(status(r));
            }
            drop_subtree(gpu_nice, Some(&mut *g), gpu, client, chan);
            objs::obj_free(g, client, chan);
        }
    }
    None
}

/// `AMPERE_CHANNEL_GPFIFO_A`: USERD = hUserdMemory[0] (+0x20) + userdOffset[0] (+0x40), which must be video memory
/// with the 512-byte USERD inside it; the error notifier = hObjectError (+0), its first system-memory page.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn channel(
    node: &mut Node,
    g: &mut Ga10xGpu,
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
    p: &mut [u8],
) -> Result<u32, i32> {
    let userd_off = u64::from(rd(p, 0x40)) | u64::from(rd(p, 0x44)) << 32;
    let userd_h = node.classes.resolve_memory_handle(client, rd(p, 0x20));
    wr(p, 0x20, userd_h);
    let userd = node.classes.memory.find(client, userd_h).map(|m| m.backing);
    let userd_pa = match userd {
        Some(nv_rs_core::rmapi::memory::Backing::Video {
            offset,
            bytes,
            scatter_id: 0,
            ..
        }) if userd_off.checked_add(0x200).is_some_and(|end| end <= bytes) => offset + userd_off,
        _ => return Ok(ST_INVALID_ARGUMENT),
    };
    let (mut err_pa, mut err_token, mut err_size, mut err_vram, mut err_mem, mut err_off) =
        (0u64, 0u64, 0u64, false, 0u32, 0u64);
    let raw_err = rd(p, 0);
    if raw_err != 0 {
        // hObjectError may be a Memory handle directly OR a ContextDma (0x2) wrapping a Memory handle + offset.
        let (resolved_err, ctx_off) = node.classes.resolve_memory_with_offset(client, raw_err);
        if resolved_err != 0 {
            wr(p, 0, resolved_err);
            if let Some(m) = node.classes.memory.find(client, resolved_err) {
                match m.backing {
                    nv_rs_core::rmapi::memory::Backing::System { pages, .. }
                        if ctx_off < m.size =>
                    {
                        let page_idx = ctx_off >> 12;
                        let page_off = ctx_off & 0xfff;
                        if unsafe {
                            nv_rs_rmapi_os_page_dma(g.gpu_id, pages, page_idx, &mut err_pa)
                        } == 0
                        {
                            err_pa += page_off;
                            err_token = pages;
                            err_size = m.size - ctx_off;
                            err_mem = resolved_err;
                            err_off = ctx_off;
                        } else {
                            err_pa = 0;
                        }
                    }
                    nv_rs_core::rmapi::memory::Backing::Video { offset, bytes, .. }
                        if ctx_off < bytes =>
                    {
                        if let Some(pa) = offset.checked_add(ctx_off) {
                            err_pa = pa;
                            err_size = bytes - ctx_off;
                            err_vram = true;
                            err_mem = resolved_err;
                            err_off = ctx_off;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    trace(
        b"channel memory (USERD, error notifier)\0",
        userd_pa as u32,
        (userd_pa >> 32) as u32,
        err_pa as u32,
        (err_pa >> 32) as u32,
    );
    objs::channel_alloc(
        g, client, parent, object, class, p, userd_pa, err_pa, err_token, err_size, err_vram,
        err_mem, err_off,
    )
}

fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from(rd(b, o)) | (u64::from(rd(b, o + 4)) << 32)
}

/// Populates GA10x kernel-managed MMU v2 4 KiB page tables for `NV_ESC_RM_MAP_MEMORY_DMA` (0x57)
/// after native `Node::map_memory_dma` resolved `dmaOffset` (+0x30).
#[inline(never)]
fn post_map_memory_dma(node: &mut Node, top: &[u8]) -> Option<u32> {
    let (client, raw_dev, dma, handle) = (rd(top, 0), rd(top, 4), rd(top, 8), rd(top, 12));
    let dev = find(client, raw_dev)?;
    let device = if dev.class == 0x2080 {
        dev.parent
    } else {
        raw_dev
    };
    let g = ga10x::get(dev.gpu)?;
    let (explicit_vas, dma_range) = match node.classes.memory.find(client, dma).map(|m| m.backing) {
        Some(nv_rs_core::rmapi::memory::Backing::Virtual { space, range })
            if space != 0 && objs::vas_root(g, client, space).is_some() =>
        {
            (Some(space), range)
        }
        Some(nv_rs_core::rmapi::memory::Backing::Virtual { range, .. }) => (None, range),
        _ => (None, None),
    };
    let vas_handle = match explicit_vas {
        Some(s) => s,
        None => match objs::ensure_device_vas_kernel_side(g, client, device) {
            Ok((0, _)) => device,
            Ok((st, _)) => return Some(st),
            Err(e) => return Some(status(Err(e))),
        },
    };
    let Some(root) = objs::vas_root(g, client, vas_handle) else {
        return Some(ST_INVALID_STATE);
    };
    let (mem_h, ctx_off) = node.classes.resolve_memory_with_offset(client, handle);
    let mem = node.classes.memory.find(client, mem_h)?;
    if mem.gpu != 0 && mem.gpu != dev.gpu {
        return Some(ST_INVALID_ARGUMENT);
    }
    let (size, backing) = (mem.size, mem.backing);
    let Some(mem_offset) = rd64(top, 0x10).checked_add(ctx_off) else {
        return Some(ST_INVALID_ARGUMENT);
    };
    let req_len = rd64(top, 0x18);
    let va = rd64(top, 0x30);
    if (va & 0xfff) != 0 || (mem_offset & 0xfff) != 0 || mem_offset > size {
        return Some(ST_INVALID_ARGUMENT);
    }
    let avail = size - mem_offset;
    let map_len = if let Some(r) = dma_range {
        if va < r.base || va > r.last {
            return Some(ST_INVALID_ARGUMENT);
        }
        let range_avail = r.last.saturating_sub(va).saturating_add(1);
        if req_len != 0 {
            let requested = req_len.min(avail);
            if requested > range_avail {
                return Some(ST_INVALID_ARGUMENT);
            }
            requested
        } else {
            avail.min(range_avail)
        }
    } else if req_len != 0 {
        req_len.min(avail)
    } else {
        avail
    };
    let Some(va_end_excl) = va.checked_add(map_len) else {
        return Some(ST_INVALID_ARGUMENT);
    };
    // Never allow user DMA mappings to overwrite kernel-reserved GR context-buffer PTEs.
    if map_len != 0 && va <= objs::KERNEL_CTX_VA_END && va_end_excl > objs::KERNEL_CTX_VA_START {
        return Some(ST_INVALID_ARGUMENT);
    }
    let pages_count = map_len.div_ceil(0x1000);
    let mut mapped = 0u64;
    let res: Result<(), i32> = match backing {
        nv_rs_core::rmapi::memory::Backing::Video { pte_kind, .. } => {
            // Translate Volta PTE kinds to Ampere/Ada kinds (GENERIC_16BX2 0xfe -> GENERIC_MEMORY 0x06,
            // SMSKED_MESSAGE 0xca -> 0x0f; matches `ga10x_kind`).
            let hw_kind = match pte_kind {
                0xfe => 0x06,
                0xca => 0x0f,
                k => k,
            };
            let mut r = Ok(());
            let visit_res = node.classes.memory.visit_video_range(
                &mem,
                mem_offset,
                map_len,
                |seg_delta, seg_phys, seg_len| {
                    if (seg_delta & 0xfff) != 0 || (seg_phys & 0xfff) != 0 {
                        r = Err(crate::ga10x_gsp::EINVAL);
                        return Err(nv_rs_core::rmapi::status::INVALID_ARGUMENT);
                    }
                    let seg_pages = seg_len.div_ceil(0x1000);
                    let mut j = 0u64;
                    while j < seg_pages {
                        let off = seg_delta + (j << 12);
                        let Some(pa) = seg_phys.checked_add(j << 12) else {
                            r = Err(crate::ga10x_gsp::EINVAL);
                            return Err(nv_rs_core::rmapi::status::INVALID_ARGUMENT);
                        };
                        if let Err(e) = g.mem.map4k_kind(root, va + off, pa, false, hw_kind) {
                            r = Err(e);
                            return Err(nv_rs_core::rmapi::status::INSUFFICIENT_RESOURCES);
                        }
                        mapped += 1;
                        j += 1;
                    }
                    Ok(())
                },
            );
            if r.is_ok() && visit_res.is_err() {
                r = Err(crate::ga10x_gsp::EINVAL);
            }
            r
        }
        nv_rs_core::rmapi::memory::Backing::System { pages, .. }
        | nv_rs_core::rmapi::memory::Backing::UserPages { pages, .. } => {
            let start_page = mem_offset >> 12;
            let mut r = Ok(());
            while mapped < pages_count {
                let mut pa = 0u64;
                if unsafe { nv_rs_rmapi_os_page_dma(g.gpu_id, pages, start_page + mapped, &mut pa) }
                    != 0
                {
                    r = Err(crate::ga10x_gsp::EINVAL);
                    break;
                }
                let off = mapped << 12;
                if let Err(e) = g.mem.map4k_kind(root, va + off, pa, true, 0) {
                    r = Err(e);
                    break;
                }
                mapped += 1;
            }
            r
        }
        _ => return Some(0),
    };
    if let Err(e) = res {
        for i in 0..mapped {
            g.mem.unmap4k(root, va + (i << 12));
        }
        let _ = g.mem.tlb_invalidate(root);
        return Some(status(Err(e)));
    }
    let _ = g.mem.tlb_invalidate(root);
    trace(
        b"map memory DMA (handle, va_lo, va_hi, pages)\0",
        handle,
        va as u32,
        (va >> 32) as u32,
        pages_count as u32,
    );
    Some(0)
}

/// Clears GA10x kernel-managed MMU v2 4 KiB PTEs for `NV_ESC_RM_UNMAP_MEMORY_DMA` (0x58).
#[inline(never)]
fn post_unmap_memory_dma(node: &mut Node, top: &[u8]) {
    let (client, raw_dev, dma, handle) = (rd(top, 0), rd(top, 4), rd(top, 8), rd(top, 12));
    let Some(dev) = find(client, raw_dev) else {
        return;
    };
    let device = if dev.class == 0x2080 {
        dev.parent
    } else {
        raw_dev
    };
    let Some(g) = ga10x::get(dev.gpu) else {
        return;
    };
    let (vas_handle, range) = match node.classes.memory.find(client, dma).map(|m| m.backing) {
        Some(nv_rs_core::rmapi::memory::Backing::Virtual { space, range })
            if space != 0 && objs::vas_root(g, client, space).is_some() =>
        {
            (space, range)
        }
        Some(nv_rs_core::rmapi::memory::Backing::Virtual { range, .. }) => (device, range),
        _ => (device, None),
    };
    let Some(root) = objs::vas_root(g, client, vas_handle) else {
        return;
    };
    let va = rd64(top, 0x18);
    let req_size = rd64(top, 0x20);
    let range_len = match range {
        Some(r) if va >= r.base && va <= r.last => r.last.saturating_sub(va).saturating_add(1),
        Some(_) => return,
        None => 0,
    };
    let mem_h = node.classes.resolve_memory_handle(client, handle);
    let mem_len = node
        .classes
        .memory
        .find(client, mem_h)
        .map_or(0, |m| m.size);
    let max_len = match (range_len, mem_len) {
        (0, m) => m,
        (r, 0) => r,
        (r, m) => r.min(m),
    };
    let unmap_len = if req_size != 0 {
        req_size.min(max_len)
    } else {
        max_len
    };
    if unmap_len == 0 || (va & 0xfff) != 0 {
        return;
    }
    let Some(va_end_excl) = va.checked_add(unmap_len) else {
        return;
    };
    if va <= objs::KERNEL_CTX_VA_END && va_end_excl > objs::KERNEL_CTX_VA_START {
        return;
    }
    let pages_count = unmap_len.div_ceil(0x1000);
    for i in 0..pages_count {
        g.mem.unmap4k(root, va + (i << 12));
    }
    let _ = g.mem.tlb_invalidate(root);
}

fn subdevice_of(client: u32, gpu: u32) -> Option<u32> {
    table()
        .iter()
        .find(|m| m.used && m.client == client && m.class == 0x2080 && m.gpu == gpu)
        .map(|m| m.object)
}

pub(crate) fn subdevice_of_for_gpu(client: u32, gpu: u32) -> Option<u32> {
    subdevice_of(client, gpu)
}
#[inline(never)]
fn free_client(gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable, client: u32) {
    let roots: [Option<u32>; 8] = {
        let mut r = [None; 8];
        let mut n = 0;
        for m in table().iter() {
            if m.used && m.class == CLASS_ROOT && m.client == client && n < 8 {
                r[n] = Some(m.gpu);
                n += 1;
            }
        }
        r
    };
    for gpu in roots.into_iter().flatten() {
        if let Some(g) = ga10x::get(gpu) {
            let r = g.rm_free(client, 0, client);
            trace(
                b"free client (client, gpu, status)\0",
                client,
                gpu,
                err(r),
                0,
            );
            if r == Ok(0) {
                objs::client_free(g, client);
            }
        }
        drop_client(gpu, client);
    }
    gpu_nice.remove_client(client);
}

#[inline(never)]
fn apply_tsg_policy_ga10x(
    g: &mut Ga10xGpu,
    client: u32,
    tsg_handle: u32,
    policy: &nv_rs_core::gpu_nice::TsgSchedulePolicy,
    sched_now: bool,
    preempt_now: bool,
    preempt_wait: bool,
) -> (
    nv_rs_core::gpu_nice::SchedSyncOutcome,
    nv_rs_core::gpu_nice::PreemptSyncOutcome,
    bool,
) {
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};
    let is_timeout = |r: Result<u32, i32>| matches!(r, Err(crate::ga10x_gsp::ETIMEDOUT) | Ok(0x65));
    let mut sched_outcome = SchedSyncOutcome::Applied;
    if sched_now {
        let mut il = (policy.interleave as u32).to_le_bytes();
        let r_il = g.rm_control_staged(
            client,
            tsg_handle,
            nv_rs_core::gpu_nice::CMD_TSG_SET_INTERLEAVE_LEVEL,
            &mut il,
        );
        if r_il != Ok(0) {
            trace(
                b"gpu_nice SET_INTERLEAVE err (tsg, status)\0",
                tsg_handle,
                err(r_il.map_err(|(e, _)| e)),
                0,
                0,
            );
            let (outcome, timed_out) = classify_ga10x_interleave_result(r_il);
            if timed_out {
                return (
                    outcome,
                    if preempt_now {
                        PreemptSyncOutcome::Rejected
                    } else {
                        PreemptSyncOutcome::Applied
                    },
                    true,
                );
            }
            sched_outcome = outcome;
        } else {
            let mut ts = policy.timeslice_us.to_le_bytes();
            let r_ts = g.rm_control(
                client,
                tsg_handle,
                nv_rs_core::gpu_nice::CMD_TSG_SET_TIMESLICE,
                &mut ts,
            );
            if r_ts != Ok(0) {
                trace(
                    b"gpu_nice SET_TIMESLICE err (tsg, status)\0",
                    tsg_handle,
                    err(r_ts),
                    0,
                    0,
                );
                if is_timeout(r_ts) {
                    return (
                        SchedSyncOutcome::PartialUnknown,
                        if preempt_now {
                            PreemptSyncOutcome::Rejected
                        } else {
                            PreemptSyncOutcome::Applied
                        },
                        true,
                    );
                }
                sched_outcome = SchedSyncOutcome::PartialUnknown;
            }
        }
    }

    let mut preempt_outcome = PreemptSyncOutcome::Applied;
    if preempt_now {
        if sched_outcome != SchedSyncOutcome::Applied {
            preempt_outcome = PreemptSyncOutcome::Rejected;
        } else {
            let mut pr = [0u8; 8];
            if preempt_wait {
                pr[0] = 1; // bWait = NV_TRUE
                pr[1] = 1; // bManualTimeout = NV_TRUE
                wr(&mut pr, 4, 5_000);
            }
            let r_pr = g.rm_control_staged(
                client,
                tsg_handle,
                nv_rs_core::gpu_nice::CMD_TSG_PREEMPT,
                &mut pr,
            );
            if r_pr != Ok(0) {
                trace(
                    b"gpu_nice PREEMPT err (tsg, status)\0",
                    tsg_handle,
                    err(r_pr.map_err(|(e, _)| e)),
                    0,
                    0,
                );
                let (po, ambiguous) = classify_ga10x_preempt_result(r_pr);
                if ambiguous {
                    return (sched_outcome, po, true);
                }
                preempt_outcome = po;
            }
        }
    }
    (sched_outcome, preempt_outcome, false)
}

/// Applies a pending `gpu_nice` TSG scheduling update onto an active GA10x+ GSP-RM session.
/// Caller holds `nv_rs_rmapi_lock`. Returns `(sched_outcome, preempt_outcome, channels_ok, timed_out)`.
#[inline(never)]
pub(crate) fn apply_gpu_nice_sync(
    action: &nv_rs_core::gpu_nice::TsgSyncAction,
) -> (
    nv_rs_core::gpu_nice::SchedSyncOutcome,
    nv_rs_core::gpu_nice::PreemptSyncOutcome,
    bool,
    bool,
) {
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};
    let Some(g) = ga10x::get(action.gpu_id) else {
        return (
            SchedSyncOutcome::Applied,
            PreemptSyncOutcome::Applied,
            true,
            false,
        );
    };
    if find(action.client, action.handle).is_none() {
        return (
            SchedSyncOutcome::Applied,
            PreemptSyncOutcome::Applied,
            true,
            false,
        );
    }
    let (sched_outcome, preempt_outcome, timed_out) = if action.sched_now || action.preempt_now {
        apply_tsg_policy_ga10x(
            g,
            action.client,
            action.handle,
            &action.policy,
            action.sched_now,
            action.preempt_now,
            action.preempt_wait,
        )
    } else {
        (
            SchedSyncOutcome::Applied,
            PreemptSyncOutcome::Applied,
            false,
        )
    };
    (sched_outcome, preempt_outcome, true, timed_out)
}

/// A file was released: its clients go, in GSP-RM too.
#[inline(never)]
pub(crate) fn close(gpu_nice: &mut nv_rs_core::gpu_nice::GpuNiceTable, owner: u64) {
    while let Some(c) = table()
        .iter()
        .find(|e| e.used && e.class == CLASS_ROOT && e.owner == owner)
        .map(|e| e.client)
    {
        free_client(gpu_nice, c);
    }
}

/// nvdriver destroyed objects of `gpu` on its own (the last device-file close: `gpu_release_with`): their GSP-RM
/// mirrors go too, so a client reopening the GPU can use the same handles again.
#[inline(never)]
pub(crate) fn sync_gpu(node: &mut Node, gpu: u32) {
    let Some(g) = ga10x::get(gpu) else { return };
    loop {
        let gone = table()
            .iter()
            .find(|m| {
                m.used
                    && m.gpu == gpu
                    && m.class == 0x80
                    && node.classes.find(m.client, m.object).is_none()
            })
            .copied();
        let Some(m) = gone else { break };
        let r = g.rm_free(m.client, m.parent, m.object);
        trace(
            b"free detached device (client, object, status)\0",
            m.client,
            m.object,
            err(r),
            0,
        );
        drop_subtree(
            &mut node.gpu_nice,
            if r == Ok(0) { Some(&mut *g) } else { None },
            gpu,
            m.client,
            m.object,
        );
    }
}

// ---- RM events (GA10x and GV100) ----

/// The deferred retry of RM events (rmapi_node.c's work item, under the RM API node's lock): what the IRQ threads
/// could not post because the node stayed busy is posted now.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_events_retry(node: *mut core::ffi::c_void) {
    crate::ga10x_events::retry(|gpu, mask| {
        unsafe { nv_rs_gpu_events(node, gpu, mask) };
    });
}

/// The non-stall interrupts of nvdriver's GPU `gpu` whose slots are in `mask` happened: every OS-event file with a
/// non-stall event registered for one of them on a subdevice of `gpu` (nvdriver's own object table says which GPU) is
/// posted (`engineNonStallIntrNotify` -> `nv_post_event`: dataless, the file's poll reports it). Returns the number
/// of non-stall events registered on the GPU for any slot. Runs under the RM API node's lock (rmapi_node.c
/// `nv_rs_rmapi_engine_events`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_events(
    node: *mut core::ffi::c_void,
    gpu: u32,
    mask: u32,
) -> u32 {
    unsafe {
        if node.is_null() {
            return 0;
        }
        let node = &*(node as *mut Node);
        let events = &node.classes.events;
        let mut registered = 0u32;
        for e in events.events.iter().flatten() {
            if !e.nonstall {
                continue;
            }
            let Some(slot) = crate::ga10x_events::slot_of_notifier(e.notify_index & 0xffff) else {
                continue;
            };
            match node.classes.find(e.client, e.source) {
                Some(entry) if entry.gpu_id == gpu => {}
                _ => continue,
            }
            registered += 1;
            if mask & (1 << slot) == 0 {
                continue;
            }
            if let Some(os) = events.os.iter().flatten().find(|o| o.serial == e.record) {
                nv_rs_rmapi_file_post(os.file);
            }
        }
        registered
    }
}

// ---- for nvdriver's UVM node (/dev/nvidia-rs-uvm) on a GA10x GPU ----

/// UVM stops a channel (`stop_channel_context`, before it unmaps the channel's buffers): a GA10x channel lives in
/// GSP-RM, so the stop and the eviction of its GR context go there. `None`: not a GA10x channel.
#[inline(never)]
pub(crate) fn ga10x_stop_channel(
    client: u32,
    handle: u32,
    immediate: bool,
) -> Option<nv_rs_core::uvm::channel_stop::ChannelStop> {
    let m = find(client, handle)?;
    if !is_gsp_channel_class(m.class) {
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    let sub = subdevice_of(client, m.gpu).unwrap_or(0);
    Some(objs::stop_channel(g, client, sub, handle, immediate))
}

/// True when `gpu` is a Turing–Blackwell GPU run by GSP-RM.
pub(crate) fn ga10x_gpu(gpu: u32) -> bool {
    ga10x::is_ga10x(gpu) || crate::gsp_bringup::has_active_session(gpu)
}

/// A leaf PTE for a GA10x GPU: the Volta kinds UVM uses mapped to Ampere's (GENERIC_16BX2 0xfe -> GENERIC_MEMORY 0x06,
/// SMSKED_MESSAGE 0xca -> 0x0f; NVIDIA's Ampere `dev_mmu.h`), and from Hopper on in MMU format version 3.
pub(crate) fn ga10x_kind(gpu: u32, pte: u64) -> u64 {
    if pte & 1 == 0 || !ga10x_gpu(gpu) {
        return pte;
    }
    let kind = match (pte >> 56) & 0xff {
        0xfe => 0x06,
        0xca => 0x0f,
        k => k,
    };
    let pte = (pte & !(0xffu64 << 56)) | (kind << 56);
    if mmu_v3(gpu) {
        nv_rs_core::uvm::mmu_v3::from_v2_pte(pte)
    } else {
        pte
    }
}

/// Whether `gpu` is run by GSP-RM and its page tables are MMU format version 3 (Hopper and later).
pub(crate) fn mmu_v3(gpu: u32) -> bool {
    ga10x::get(gpu).is_some_and(|g| g.mem.v3)
}

/// Where the doorbell page is in `gpu`'s BAR1. `None`: only in BAR0 (before Hopper).
pub(crate) fn bar1_doorbell(gpu: u32) -> Option<u64> {
    ga10x::get(gpu).map(|g| g.mem.bar1_doorbell).filter(|d| *d != 0)
}

/// TLB invalidate of a GA10x GPU (all PDBs). `None`: not one; `Some(false)`: the invalidate timed out.
pub(crate) fn ga10x_flush(gpu: u32) -> Option<bool> {
    let g = ga10x::get(gpu)?;
    let ok = g.mem.tlb_invalidate(0).is_ok();
    if !ok {
        crate::ga10x_gsp::error(g.pci, b"TLB invalidate timed out\0", 0, 0, 0, 0);
    }
    Some(ok)
}

/// Flushes MMU TLBs on every active GSP-RM GPU (for broadcast `gpu_id == 0` flushes on
/// pure GSP-RM or mixed Pre-GSP + GSP-RM hosts, #127).
pub(crate) fn ga10x_flush_all() {
    ga10x::each_active(|g| {
        if g.mem.tlb_invalidate(0).is_err() {
            crate::ga10x_gsp::error(g.pci, b"TLB invalidate timed out\0", 0, 0, 0, 0);
        }
    });
}

/// The UVM page directory of an externally owned VA space of a GA10x GPU: SET_PAGE_DIRECTORY (root, its
/// entries, aperture) or UNSET_PAGE_DIRECTORY in GSP-RM, on the device above the space. `None`: not one.
#[inline(never)]
pub(crate) fn ga10x_page_directory(
    client: u32,
    vas: u32,
    root: Option<u64>,
    sysmem: bool,
) -> Option<u32> {
    let m = find(client, vas)?;
    if m.class != 0x90f1 {
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    let device = match find(client, m.parent) {
        Some(p) if p.class == 0x2080 => p.parent,
        Some(p) => p.object,
        None => return None,
    };
    let r = match root {
        Some(r) => objs::set_page_directory(g, client, device, vas, r, sysmem),
        None => objs::unset_page_directory(g, client, device, vas),
    };
    trace(
        b"page directory (VA space, set, root, status)\0",
        vas,
        u32::from(root.is_some()),
        (root.unwrap_or(0) >> 12) as u32,
        err(r),
    );
    Some(status(r))
}

/// UVM_REGISTER_CHANNEL on a GA10x channel, out of line (keeps nvdriver's generic frame small): fills `out` with
/// the channel's runlist, group and context buffers; false when the channel is not a GA10x one.
#[inline(never)]
pub(crate) fn ga10x_retain_into(
    client: u32,
    object: u32,
    out: &mut nv_rs_core::uvm::va_space::ChannelInfo,
) -> bool {
    let Some(m) = find(client, object) else {
        return false;
    };
    if !is_gsp_channel_class(m.class) {
        return false;
    }
    let Some(g) = ga10x::get(m.gpu) else {
        return false;
    };
    let (mut ids, mut pa, mut size) = ([0u32; 12], [0u64; 12], [0u64; 12]);
    let Some((runlist, tsg, n)) =
        objs::channel_info(g, client, object, &mut ids, &mut pa, &mut size)
    else {
        return false;
    };
    out.token = (u64::from(client) << 32) | u64::from(object);
    out.runlist_id = runlist;
    out.tsg = Some(tsg);
    let n = n.min(out.resources.len());
    for i in 0..n {
        out.resources[i] = nv_rs_core::uvm::va_space::ChannelResource {
            id: ids[i],
            descriptor: pa[i],
            alignment: 4096,
            size: size[i],
            page_size: 4096,
        };
    }
    out.resource_count = n;
    trace(
        b"UVM retain channel (channel, runlist, group, buffers)\0",
        object,
        runlist,
        tsg,
        n as u32,
    );
    true
}

/// The binding of a GA10x channel's context buffers at the VAs UVM chose: PROMOTE_CTX with VAs in GSP-RM. `None`:
/// not a GA10x channel.
#[inline(never)]
pub(crate) fn ga10x_bind(client: u32, handle: u32, resources: &[(u32, u64)]) -> Option<u32> {
    let m = find(client, handle)?;
    if !is_gsp_channel_class(m.class) {
        return None;
    }
    let g = ga10x::get(m.gpu)?;
    if resources.is_empty() {
        // a channel without a GR context (copy engines): nothing to bind (NVIDIA's UVM sends no PROMOTE_CTX either)
        return Some(0);
    }
    let sub = subdevice_of(client, m.gpu)?;
    let (mut ids, mut vas) = ([0u32; 16], [0u64; 16]);
    let n = resources.len().min(16);
    for i in 0..n {
        ids[i] = resources[i].0;
        vas[i] = resources[i].1;
    }
    let st = status(objs::bind_channel(
        g,
        client,
        sub,
        handle,
        &ids[..n],
        &vas[..n],
    ));
    trace(
        b"UVM bind channel (channel, buffers, main VA, status)\0",
        handle,
        n as u32,
        (vas[0] >> 12) as u32,
        st,
    );
    Some(st)
}

/// P2P between GPUs one of which is a GA10x: the bus address of `owner`'s video memory at `vram_off` (`len` bytes)
/// through its BAR1 identity window (the GA10x one maps all of VRAM; a V100's nvdriver window as far as
/// `bar1_identity_bytes` says). The mapping GPU's PTEs then point there with the system-memory aperture: a PCIe write
/// to the peer's BAR (no mailbox, nothing asked of GSP-RM). `None`: not such a pair, or outside the window.
#[inline(never)]
pub(crate) fn ga10x_peer_bar1(local: u32, owner: u32, vram_off: u64, len: u64) -> Option<u64> {
    if !ga10x_gpu(local) && !ga10x_gpu(owner) {
        return None;
    }
    let end = vram_off.checked_add(len)?;
    if let Some(g) = ga10x::get(owner) {
        if end > g.mem.bar1_mapped {
            return None;
        }
        return Some(g.mem.bar1_phys + vram_off);
    }
    if end > crate::rmapi_node::bar1_identity_bytes(owner) {
        return None;
    }
    unsafe { crate::rmapi_node::bar1_p2p_bus_base(owner) }.map(|b| b + vram_off)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ga10x_gsp::{ENODEV, ETIMEDOUT};
    use nv_rs_core::gpu_nice::{PreemptSyncOutcome, SchedSyncOutcome};

    #[test]
    fn staged_error_distinguishes_stopped_transport_from_post_publish_enodev() {
        // Pre-publication ENODEV (transport already stopped) -> confirmed rejection.
        assert!(!is_ga10x_ambiguous_staged(Err((ENODEV, false))));
        assert_eq!(
            classify_ga10x_interleave_result(Err((ENODEV, false))),
            (SchedSyncOutcome::UnchangedFailed, false)
        );
        assert_eq!(
            classify_ga10x_preempt_result(Err((ENODEV, false))),
            (PreemptSyncOutcome::Rejected, false)
        );

        // Post-publication ENODEV (e.g. drop_message stopped transport in wait()) -> potentially applied.
        assert!(is_ga10x_ambiguous_staged(Err((ENODEV, true))));
        assert_eq!(
            classify_ga10x_interleave_result(Err((ENODEV, true))),
            (SchedSyncOutcome::PartialUnknown, false)
        );
        assert_eq!(
            classify_ga10x_preempt_result(Err((ENODEV, true))),
            (PreemptSyncOutcome::AmbiguousTimeout, true)
        );

        // Timeout (0x65 or post-publish ETIMEDOUT) -> ambiguous + timed_out = true.
        assert!(is_ga10x_ambiguous_staged(Ok(0x65)));
        assert_eq!(
            classify_ga10x_interleave_result(Err((ETIMEDOUT, true))),
            (SchedSyncOutcome::PartialUnknown, true)
        );
    }
}
