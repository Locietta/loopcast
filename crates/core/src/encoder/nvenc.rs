//! Synchronous, zero-reorder NVENC on the capture D3D11 device.
//! The ABI below is pinned to nvEncodeAPI.h 12.0, Windows x64. Keep the
//! reserved tails and version constants together when updating the ABI.

use std::ffi::{CStr, c_void};
use std::ptr::null_mut;

use super::{BitstreamFixer, EncodedFrame, EncoderConfig, Gpu, VideoCodec, rate_control_targets};
use anyhow::{Context, Result, ensure};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::core::{GUID, Interface};

type Ptr = *mut c_void;
type Status = i32;
type Call<T> = Option<unsafe extern "system" fn(Ptr, *mut T) -> Status>;
type Release = Option<unsafe extern "system" fn(Ptr, Ptr) -> Status>;

const API: u32 = 12;
const fn ver(rev: u32) -> u32 {
    0x7000_0000 | (rev << 16) | API
}
const fn extended(rev: u32) -> u32 {
    ver(rev) | 0x8000_0000
}
const P4: GUID = GUID::from_u128(0x90a7b826_df06_4862_b9d2_cd6d73a08681);
const ULTRA_LOW_LATENCY: u32 = 3;
const NV12: u32 = 1;
const DIRECTX: u32 = 0;
const FORCE_IDR: u32 = 2;
const OUTPUT_HEADERS: u32 = 4;

// All fields are integers, raw pointers, GUIDs, nullable function pointers
// or nested plain data. Zero initialization also clears every reserved field.
macro_rules! record {
    ($name:ident, $size:literal, $version:expr, {$($field:ident: $ty:ty),* $(,)?}) => {
        #[repr(C,align(8))]
        struct $name {version:u32, $($field:$ty),*}
        const _: ()=assert!(size_of::<$name>()==$size);
        impl $name {
            fn new()->Self {
                let mut v:Self=unsafe {std::mem::zeroed()};
                v.version=$version;
                v
            }
        }
    }
}
record!(Functions,2552,ver(2),{
    _queries:[usize;11], initialize:Call<Init>, _inputs:[usize;2],
    create_buffer:Call<Buffer>, destroy_buffer:Release, encode:Call<Picture>,
    lock:Call<Lock>, unlock:Release, _events:[usize;6], map:Call<Map>, unmap:Release,
    destroy:Option<unsafe extern "system" fn(Ptr)->Status>, _invalidate:usize,
    open:Option<unsafe extern "system" fn(*mut Open,*mut Ptr)->Status>,
    register:Call<Register>,unregister:Release,reconfigure:Call<Reconfigure>,
    _other:[usize;6],
    preset:Option<unsafe extern "system" fn(Ptr,GUID,GUID,u32,*mut Preset)->Status>,
    _tail:[usize;278]
});
record!(Open,1552,ver(1),{device_type:u32, device:Ptr, _reserved:Ptr, api:u32, _tail:[u8;1524]});
record!(Buffer,776,ver(1),{_reserved:[u32;3],handle:Ptr,_tail:[u8;752]});
record!(Init,1808,extended(5),{
    codec:GUID,preset:GUID,width:u32,height:u32,dar_w:u32,dar_h:u32,fps:u32,denominator:u32,
    asynchronous:u32,enable_ptd:u32,_flags:[u32;3],_private:Ptr,config:*mut Config,
    max_w:u32,max_h:u32,_hints:[u32;8],tuning:u32,_tail:[u8;1668]
});
record!(Reconfigure,1824,extended(1),{init:Init,flags:u32});
record!(Preset,5128,extended(4),{config:Config,_tail:[u8;1536]});
record!(Config,3584,extended(8),{
    profile:GUID,gop:u32,interval_p:u32,_mode:[u32;3],
    rc_version:u32,rc_mode:u32,_qp:[u32;3],mean:u32,peak:u32,vbv:u32,delay:u32,rc_flags:u32,
    _quantizers:[u8;48],quality:u16,lookahead:u16,_rc_tail:[u8;36],
    codec:[u32;448],_tail:[u8;1624]
});
record!(Register,1536,ver(4),{
    kind:u32,width:u32,height:u32,pitch:u32,subresource:u32,resource:Ptr,registered:Ptr,format:u32,_tail:[u8;1492]
});
record!(Map,1544,ver(4),{subresource:u32,_input:Ptr,registered:Ptr,mapped:Ptr,format:u32,_tail:[u8;1508]});
record!(Picture,3360,extended(6),{
    width:u32,height:u32,pitch:u32,flags:u32,index:u32,time:u64,duration:u64,
    input:Ptr,output:Ptr,event:Ptr,format:u32,structure:u32,_tail:[u8;3288]
});
record!(Lock,1544,ver(2),{
    flags:u32,output:Ptr,_offsets:Ptr,index:u32,status:u32,slices:u32,len:u32,
    time:u64,duration:u64,data:*const u8,kind:u32,_tail:[u8;1476]
});

const _: () = {
    assert!(std::mem::offset_of!(Functions, preset) == 320);
    assert!(std::mem::offset_of!(Functions, open) == 240);
    assert!(std::mem::offset_of!(Config, codec) == 168);
    assert!(std::mem::offset_of!(Init, config) == 88);
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemDirectoryW(path: *mut u16, len: u32) -> u32;
    fn LoadLibraryW(path: *const u16) -> Ptr;
    fn GetProcAddress(module: Ptr, name: *const i8) -> Ptr;
    fn FreeLibrary(module: Ptr) -> i32;
}
struct Library(Ptr);
impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.0);
        }
    }
}

fn check(status: Status, op: &str) -> Result<()> {
    ensure!(status == 0, "{op} NVENC status {status}");
    Ok(())
}

impl Library {
    fn load() -> Result<(Self, Functions)> {
        let mut path = vec![0u16; 261];
        let len = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
        ensure!(len > 0 && len < path.len(), "missing Windows system directory");
        path.truncate(len);
        path.extend("\\nvEncodeAPI64.dll\0".encode_utf16());
        let module = unsafe { LoadLibraryW(path.as_ptr()) };
        ensure!(!module.is_null(), "nvEncodeAPI64.dll unavailable");
        let lib = Self(module);
        let symbol = |name: &CStr| -> Result<Ptr> {
            let p = unsafe { GetProcAddress(module, name.as_ptr()) };
            ensure!(!p.is_null(), "missing {name:?}");
            Ok(p)
        };
        // SAFETY: the two named exports use the Windows NVENC API calling convention.
        unsafe {
            let version: unsafe extern "system" fn(*mut u32) -> Status =
                std::mem::transmute(symbol(c"NvEncodeAPIGetMaxSupportedVersion")?);
            let create: unsafe extern "system" fn(*mut Functions) -> Status =
                std::mem::transmute(symbol(c"NvEncodeAPICreateInstance")?);
            let mut max = 0;
            check(version(&mut max), "GetMaxSupportedVersion")?;
            ensure!(max >= API << 4, "NVENC driver API {max:#x} predates 12.0");
            let mut f = Functions::new();
            check(create(&mut f), "CreateInstance")?;
            ensure!(
                f.destroy.is_some()
                    && f.destroy_buffer.is_some()
                    && f.unregister.is_some()
                    && f.unmap.is_some()
                    && f.unlock.is_some(),
                "incomplete NVENC cleanup functions"
            );
            Ok((lib, f))
        }
    }
}

impl Config {
    fn bitrate(&mut self, bps: u32) {
        let t = rate_control_targets(bps);
        self.mean = t.mean_bps;
        self.peak = t.peak_bps;
        self.vbv = (self.mean / 5).max(1); // 200 ms, in bits
        self.delay = self.vbv;
    }

    fn configure(&mut self, codec: VideoCodec, cfg: EncoderConfig) {
        self.gop = cfg.fps.saturating_mul(4);
        self.interval_p = 1;
        self.rc_mode = 1; // NV_ENC_PARAMS_RC_VBR
        self.bitrate(cfg.bitrate_bps);
        self.rc_flags |= (1 << 3) | (1 << 9); // enableAQ, zeroReorderDelay
        self.rc_flags &= !(1 << 5); // enableLookahead
        self.lookahead = 0;
        self.quality = 0;
        // DWORD offsets in the NV_ENC_CODEC_CONFIG union (12.0). The H.26x
        // VUI starts at byte 72 / 64. Signal limited range and BT.709.
        let words = &mut self.codec;
        let vui = match codec {
            VideoCodec::H264 => {
                words[0] |= 1 << 12; // repeatSPSPPS
                words[2] = self.gop;
                72 / 4
            }
            VideoCodec::Hevc => {
                words[4] |= 1 << 7; // repeatSPSPPS
                words[5] = self.gop;
                64 / 4
            }
            VideoCodec::Av1 => {
                words[4] = (words[4] | (1 << 5)) & !1; // repeatSeqHdr, low-overhead OBU format
                words[5] = self.gop;
                words[17..21].copy_from_slice(&[1, 1, 1, 0]);
                return;
            }
        };
        words[vui + 2..vui + 9].copy_from_slice(&[1, 5, 0, 1, 1, 1, 1]);
    }
}

pub(super) struct Nvenc {
    f: Functions,
    session: Ptr,
    output: Ptr,
    resources: Vec<(ID3D11Texture2D, Ptr)>,
    params: Reconfigure,
    config: Box<Config>,
    fixer: BitstreamFixer,
    index: u32,
    _gpu: Gpu,
    _library: Library,
}

impl Nvenc {
    pub(super) fn new(gpu: &Gpu, codec: VideoCodec, cfg: EncoderConfig) -> Result<Self> {
        let (library, f) = Library::load()?;
        let mut open = Open::new();
        open.device_type = DIRECTX;
        open.device = gpu.device.as_raw();
        open.api = API;
        let mut session = null_mut();
        unsafe { check(f.open.context("open")?(&mut open, &mut session), "OpenEncodeSessionEx")? };
        let mut enc = Self {
            f,
            session,
            output: null_mut(),
            resources: Vec::new(),
            params: Reconfigure::new(),
            config: Box::new(Config::new()),
            fixer: BitstreamFixer::new(codec),
            index: 0,
            _gpu: gpu.clone(),
            _library: library,
        };
        let guid = match codec {
            VideoCodec::H264 => GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf),
            VideoCodec::Hevc => GUID::from_u128(0x790cdc88_4522_4d7b_9425_bda9975f7603),
            VideoCodec::Av1 => GUID::from_u128(0x0a352289_0aa7_4759_862d_5d15cd16d254),
        };
        let mut preset = Preset::new();
        preset.config = Config::new();
        unsafe {
            check(
                enc.f.preset.context("preset")?(session, guid, P4, ULTRA_LOW_LATENCY, &mut preset),
                "GetEncodePresetConfigEx",
            )?
        };
        *enc.config = preset.config;
        enc.config.configure(codec, cfg);
        let init = &mut enc.params.init;
        *init = Init::new();
        init.codec = guid;
        init.preset = P4;
        init.width = cfg.width;
        init.height = cfg.height;
        init.dar_w = cfg.width;
        init.dar_h = cfg.height;
        init.fps = cfg.fps;
        init.denominator = 1;
        init.enable_ptd = 1;
        init.config = &mut *enc.config;
        init.tuning = ULTRA_LOW_LATENCY;
        let mut buffer = Buffer::new();
        unsafe {
            check(
                enc.f.initialize.context("initialize")?(session, init),
                "InitializeEncoder",
            )?;
            check(
                enc.f.create_buffer.context("create_buffer")?(session, &mut buffer),
                "CreateBitstreamBuffer",
            )?;
        }
        enc.output = buffer.handle;
        Ok(enc)
    }

    pub(super) fn bitrate(&self) -> u32 {
        self.config.mean
    }

    pub(super) fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        let old = self.bitrate();
        if bps.abs_diff(old) < (old / 10).max(1) {
            return Ok(());
        }
        let reconfigure = self.f.reconfigure.context("reconfigure")?;
        self.config.bitrate(bps);
        self.params.init.config = &mut *self.config;
        let status = unsafe { reconfigure(self.session, &mut self.params) };
        if status != 0 {
            self.config.bitrate(old)
        }
        check(status, "ReconfigureEncoder")
    }

    fn register(&mut self, texture: &ID3D11Texture2D) -> Result<Ptr> {
        if let Some((_, ptr)) = self.resources.iter().find(|(t, _)| t == texture) {
            return Ok(*ptr);
        }
        // Resources stay registered across frames, but a pool resize must
        // not retain every old allocation. No mappings survive encode().
        if self.resources.len() >= 6 {
            unsafe {
                check(
                    self.f.unregister.unwrap()(self.session, self.resources[0].1),
                    "UnregisterResource",
                )?
            };
            self.resources.remove(0);
        }
        let mut reg = Register::new();
        reg.kind = DIRECTX;
        reg.width = self.params.init.width;
        reg.height = self.params.init.height;
        reg.resource = texture.as_raw();
        reg.format = NV12;
        unsafe {
            check(
                self.f.register.context("register")?(self.session, &mut reg),
                "RegisterResource",
            )?
        };
        self.resources.push((texture.clone(), reg.registered));
        Ok(reg.registered)
    }

    pub(super) fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        time: i64,
        key: bool,
        out: &mut Vec<EncodedFrame>,
    ) -> Result<()> {
        let mut map = Map::new();
        map.registered = self.register(texture)?;
        unsafe { check(self.f.map.context("map")?(self.session, &mut map), "MapInputResource")? };
        let result = self.encode_mapped(&map, time, key);
        let unmap = unsafe { self.f.unmap.unwrap()(self.session, map.mapped) };
        out.push(result?);
        check(unmap, "UnmapInputResource")
    }

    fn encode_mapped(&mut self, map: &Map, time: i64, key: bool) -> Result<EncodedFrame> {
        let init = &self.params.init;
        let mut pic = Picture::new();
        pic.input = map.mapped;
        pic.output = self.output;
        pic.format = map.format;
        pic.width = init.width;
        pic.height = init.height;
        pic.structure = 1; // NV_ENC_PIC_STRUCT_FRAME
        pic.time = time as u64;
        pic.index = self.index;
        self.index = self.index.wrapping_add(1);
        pic.duration = 10_000_000 / u64::from(init.fps);
        if key {
            pic.flags = FORCE_IDR | OUTPUT_HEADERS
        }
        let mut lock = Lock::new();
        lock.output = self.output;
        // No B pictures, lookahead or async events. A successful lock
        // completes this picture before the input is unmapped and reused.
        unsafe {
            check(
                self.f.encode.context("encode")?(self.session, &mut pic),
                "EncodePicture",
            )?;
            check(self.f.lock.context("lock")?(self.session, &mut lock), "LockBitstream")?;
            let bytes = if lock.data.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(lock.data, lock.len as usize)
            };
            let fixed = self.fixer.fix(bytes, lock.kind == 3);
            check(self.f.unlock.unwrap()(self.session, self.output), "UnlockBitstream")?;
            ensure!(!fixed.data.is_empty(), "empty NVENC output");
            Ok(EncodedFrame {
                data: fixed.data,
                keyframe: fixed.keyframe,
                time_100ns: lock.time as i64,
            })
        }
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        unsafe {
            for (_, registered) in &self.resources {
                self.f.unregister.unwrap()(self.session, *registered);
            }
            if !self.output.is_null() {
                self.f.destroy_buffer.unwrap()(self.session, self.output);
            }
            self.f.destroy.unwrap()(self.session);
        }
    }
}
