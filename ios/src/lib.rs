//! Tinydroid iOS Runtime (`staticlib` for Swift/UIKit/Metal host).
//!
//! Solves the 5 iOS sideloading blockers:
//! 1. W^X / No JIT: runs `tinydroid-core` in pure-Rust interpreter mode on `aarch64`.
//! 2. No `fork`/`exec`: switches Android apps in-process by dropping and rebooting `Machine`.
//! 3. XNU / Jetsam memory safety: no `SIGSEGV` page-faulting, plus `memory_warning()` GC/trim.
//! 4. WebView without Chrome/Chromium: bridges `Host::web` / `web_said` to iOS `WKWebView`.
//! 5. Self-contained C ABI for Xcode / `.ipa` packaging (AltStore / SideStore / TrollStore).

mod fs;

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tinydroid_core::gfx::geom::IRect;
use tinydroid_core::machine::{Config, Event, Machine};
use tinydroid_core::vm::Host;

static START: OnceLock<Instant> = OnceLock::new();

struct SharedQueues {
    frame_w: i32,
    frame_h: i32,
    frame_buf: Vec<u8>,
    frame_dirty: bool,
    audio_buf: VecDeque<i16>,
    audio_listening: bool,
    web_out: VecDeque<String>,
    web_in: VecDeque<(u32, String)>,
    events: VecDeque<String>,
}

impl SharedQueues {
    fn new(w: i32, h: i32) -> Self {
        let len = (w.max(1) as usize) * (h.max(1) as usize) * 4;
        Self {
            frame_w: w,
            frame_h: h,
            frame_buf: vec![0u8; len],
            frame_dirty: false,
            audio_buf: VecDeque::with_capacity(16384),
            audio_listening: false,
            web_out: VecDeque::new(),
            web_in: VecDeque::new(),
            events: VecDeque::new(),
        }
    }
}

static QUEUES: OnceLock<Mutex<SharedQueues>> = OnceLock::new();

fn queues() -> &'static Mutex<SharedQueues> {
    QUEUES.get_or_init(|| Mutex::new(SharedQueues::new(720, 1280)))
}

static LOG_FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
static LOG_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn init_log_file(data_dir: &str) {
    use std::os::unix::io::AsRawFd;
    use std::path::Path;
    let log_path = Path::new(data_dir)
        .parent()
        .unwrap_or_else(|| Path::new(data_dir))
        .join("tinydroid.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .ok();
    if let Some(ref f) = file {
        LOG_FD.store(f.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
    }
    *LOG_FILE.get_or_init(|| Mutex::new(None)).lock().unwrap() = file;
}

extern "C" fn crash_signal_handler(sig: c_int, info: *mut libc::siginfo_t, _ctx: *mut std::ffi::c_void) {
    let fd = LOG_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let addr = if info.is_null() {
            0usize
        } else {
            #[cfg(any(target_os = "ios", target_os = "macos"))]
            unsafe { (*info).si_addr as usize }
            #[cfg(not(any(target_os = "ios", target_os = "macos")))]
            unsafe { (*info).si_addr() as usize }
        };
        let mut buf = [0u8; 96];
        let prefix = b"[SIGNAL] sig=";
        let mut i = 0;
        buf[..prefix.len()].copy_from_slice(prefix);
        i += prefix.len();
        let s = sig as u32;
        if s >= 10 {
            buf[i] = b'0' + ((s / 10) % 10) as u8;
            i += 1;
        }
        buf[i] = b'0' + (s % 10) as u8;
        i += 1;
        let mid = b" addr=0x";
        buf[i..i + mid.len()].copy_from_slice(mid);
        i += mid.len();
        for shift in (0..16).rev() {
            let nib = ((addr >> (shift * 4)) & 0xf) as u8;
            buf[i] = if nib < 10 { b'0' + nib } else { b'a' + nib - 10 };
            i += 1;
        }
        buf[i] = b'\n';
        i += 1;
        unsafe { libc::write(fd, buf.as_ptr() as *const _, i) };
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = crash_signal_handler as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGABRT] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

fn write_log(line: &str) {
    use std::io::Write;
    eprintln!("{line}");
    if let Some(m) = LOG_FILE.get() {
        if let Ok(mut guard) = m.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
        }
    }
}

struct SockEntry {
    fd: c_int,
    udp: bool,
    last_err: i32,
}

struct IosHost {
    socks: HashMap<i32, SockEntry>,
    next_sock: i32,
    net_bytes: [u64; 4],
}

impl IosHost {
    fn new() -> Self {
        Self {
            socks: HashMap::new(),
            next_sock: 1,
            net_bytes: [0; 4],
        }
    }
}

impl Drop for IosHost {
    fn drop(&mut self) {
        for (_, s) in self.socks.drain() {
            unsafe { libc::close(s.fd) };
        }
    }
}

impl Host for IosHost {
    fn now(&self) -> u64 {
        let start = START.get_or_init(Instant::now);
        start.elapsed().as_nanos() as u64 + 1_000_000_000
    }

    fn wall_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn log(&mut self, prio: i32, tag: &str, msg: &str) {
        if prio >= 3 {
            write_log(&format!("[{prio}][{tag}] {msg}"));
        }
    }

    fn random(&mut self, b: &mut [u8]) {
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        unsafe {
            extern "C" {
                fn arc4random_buf(buf: *mut std::ffi::c_void, nbytes: usize);
            }
            arc4random_buf(b.as_mut_ptr() as *mut std::ffi::c_void, b.len());
        }
        #[cfg(not(any(target_os = "ios", target_os = "macos")))]
        {
            if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                use std::io::Read;
                let _ = f.read_exact(b);
            }
        }
    }

    fn turned(&mut self, w: i32, h: i32) {
        let mut q = queues().lock().unwrap();
        q.frame_w = w;
        q.frame_h = h;
        q.frame_buf.resize((w.max(1) as usize) * (h.max(1) as usize) * 4, 0);
        q.events.push_back(format!("turned {w} {h}"));
    }

    fn show(&mut self, all: &IRect, part: &IRect, px: &[u8], stride: usize, more: bool) {
        let mut q = queues().lock().unwrap();
        let fw = q.frame_w.max(1) as usize;
        let fh = q.frame_h.max(1) as usize;
        let pw = part.w().max(0) as usize;
        let ph = part.h().max(0) as usize;
        for row in 0..ph {
            let dy = part.t as usize + row;
            if dy >= fh {
                break;
            }
            let dx = part.l.max(0) as usize;
            let copy_w = pw.min(fw.saturating_sub(dx));
            let src_off = row * stride;
            let dst_off = (dy * fw + dx) * 4;
            let bytes = copy_w * 4;
            if src_off + bytes <= px.len() && dst_off + bytes <= q.frame_buf.len() {
                q.frame_buf[dst_off..dst_off + bytes]
                    .copy_from_slice(&px[src_off..src_off + bytes]);
            }
        }
        if part.b == all.b && !more {
            q.frame_dirty = true;
        }
    }

    fn listening(&self) -> bool {
        queues().lock().unwrap().audio_listening
    }

    fn audio(&mut self, pcm: &[i16]) {
        let mut q = queues().lock().unwrap();
        if q.audio_buf.len() < 48000 * 2 {
            q.audio_buf.extend(pcm.iter().copied());
        }
    }

    fn web(&mut self, cmd: &str) -> bool {
        let mut q = queues().lock().unwrap();
        q.web_out.push_back(cmd.to_string());
        true
    }

    fn web_said(&mut self) -> Option<(u32, String)> {
        queues().lock().unwrap().web_in.pop_front()
    }

    fn resolve(&mut self, host: &str) -> Result<Vec<Vec<u8>>, i32> {
        use std::net::ToSocketAddrs;
        let addrs = (host, 0u16).to_socket_addrs().map_err(|_| 2)?;
        let mut out = Vec::new();
        for a in addrs {
            match a.ip() {
                std::net::IpAddr::V4(v4) => out.push(v4.octets().to_vec()),
                std::net::IpAddr::V6(v6) => out.push(v6.octets().to_vec()),
            }
        }
        if out.is_empty() {
            Err(2)
        } else {
            Ok(out)
        }
    }

    fn net_socket(&mut self, family: i32, ty: i32) -> Result<i32, i32> {
        let fam = if family == 10 { libc::AF_INET6 } else { libc::AF_INET };
        let udp = ty == 2;
        let stype = if udp { libc::SOCK_DGRAM } else { libc::SOCK_STREAM };
        let fd = unsafe { libc::socket(fam, stype, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(13));
        }
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL, 0);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let id = self.next_sock;
        self.next_sock += 1;
        self.socks.insert(id, SockEntry { fd, udp, last_err: 0 });
        Ok(id)
    }

    fn net_connect(&mut self, h: i32, ip: &[u8], port: u16) -> Result<(), i32> {
        let entry = self.socks.get_mut(&h).ok_or(9)?;
        let rc = if ip.len() == 4 {
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = port.to_be();
            sa.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes([ip[0], ip[1], ip[2], ip[3]]),
            };
            unsafe {
                libc::connect(
                    entry.fd,
                    &sa as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        } else if ip.len() == 16 {
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = port.to_be();
            sa.sin6_addr.s6_addr.copy_from_slice(ip);
            unsafe {
                libc::connect(
                    entry.fd,
                    &sa as *const libc::sockaddr_in6 as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        } else {
            return Err(22);
        };
        if rc == 0 {
            entry.last_err = 0;
            Ok(())
        } else {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(101);
            if e == libc::EINPROGRESS {
                Err(115)
            } else {
                entry.last_err = e;
                Err(e)
            }
        }
    }

    fn net_send(&mut self, h: i32, b: &[u8], _to: Option<(&[u8], u16)>) -> Result<usize, i32> {
        let entry = self.socks.get_mut(&h).ok_or(9)?;
        let n = unsafe { libc::send(entry.fd, b.as_ptr() as *const _, b.len(), 0) };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(32);
            Err(if e == libc::EAGAIN || e == libc::EWOULDBLOCK { 11 } else { e })
        } else {
            self.net_bytes[2] += n as u64;
            self.net_bytes[3] += 1;
            Ok(n as usize)
        }
    }

    fn net_recv(&mut self, h: i32, b: &mut [u8], peek: bool) -> Result<(usize, Option<(Vec<u8>, u16)>), i32> {
        let entry = self.socks.get_mut(&h).ok_or(9)?;
        let flags = if peek { libc::MSG_PEEK } else { 0 };
        let n = unsafe { libc::recv(entry.fd, b.as_mut_ptr() as *mut _, b.len(), flags) };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(107);
            Err(if e == libc::EAGAIN || e == libc::EWOULDBLOCK { 11 } else { e })
        } else {
            if !peek {
                self.net_bytes[0] += n as u64;
                self.net_bytes[1] += 1;
            }
            Ok((n as usize, None))
        }
    }

    fn net_udp(&mut self, h: i32) -> bool {
        self.socks.get(&h).map_or(false, |s| s.udp)
    }

    fn net_poll(&mut self, h: i32) -> u16 {
        let Some(entry) = self.socks.get(&h) else { return 0 };
        let mut p = libc::pollfd {
            fd: entry.fd,
            events: libc::POLLIN | libc::POLLOUT,
            revents: 0,
        };
        unsafe { libc::poll(&mut p, 1, 0) };
        p.revents as u16
    }

    fn net_error(&mut self, h: i32) -> i32 {
        let Some(entry) = self.socks.get_mut(&h) else { return 111 };
        let mut err: c_int = 0;
        let mut len = std::mem::size_of::<c_int>() as libc::socklen_t;
        unsafe {
            libc::getsockopt(
                entry.fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut err as *mut _ as *mut _,
                &mut len,
            );
        }
        if err != 0 {
            entry.last_err = err;
        }
        entry.last_err
    }

    fn net_close(&mut self, h: i32) {
        if let Some(s) = self.socks.remove(&h) {
            unsafe { libc::close(s.fd) };
        }
    }

    fn net_count(&mut self) -> [u64; 4] {
        self.net_bytes
    }
}

struct RuntimeState {
    system_dir: String,
    data_dir: String,
    w: i32,
    h: i32,
    dpi: i32,
    locale: String,
    tz: String,
    bound_apks: Vec<(String, String)>,
    machine: Option<Machine>,
}

impl RuntimeState {
    fn boot(&mut self, open_target: &str) -> Result<(), String> {
        // Single-process app switching: save and drop old Machine first so Only::THERE is freed.
        if let Some(mut old) = self.machine.take() {
            old.vm.ext.files.fs.sync();
            drop(old);
        }
        let mut f = fs::IosFs::new(&self.system_dir, &self.data_dir)?;
        for (guest, host) in &self.bound_apks {
            f.bind_apk(guest, host);
        }
        let mut jars = Vec::new();
        if let Some(d) = f.map_system("/system/framework/tinydroid.dex") {
            jars.push(("/system/framework/tinydroid.jar".to_string(), d));
        }
        for i in 1.. {
            let name = if i == 1 {
                "classes.dex".to_string()
            } else {
                format!("classes{i}.dex")
            };
            let Some(d) = f.map_system(&format!("/system/framework/{name}")) else {
                break;
            };
            jars.push(("/system/framework/framework.jar".to_string(), d));
        }
        if jars.is_empty() {
            return Err(format!("no framework DEX files found in {}/system/framework", self.system_dir));
        }
        let mut cfg = Config {
            w: self.w,
            h: self.h,
            dpi: self.dpi,
            cache: "/data/cache".into(),
            net: true,
            budget_mb: 128,
            ..Default::default()
        };
        cfg.here(self.locale.clone(), self.tz.clone(), None, "");
        let mut m = Machine::new(Box::new(IosHost::new()), Box::new(f), &jars, &cfg)?;
        m.open(open_target)?;
        self.machine = Some(m);
        Ok(())
    }
}

static LAST_ERR: OnceLock<Mutex<String>> = OnceLock::new();

fn set_last_error(msg: String) {
    *LAST_ERR.get_or_init(|| Mutex::new(String::new())).lock().unwrap() = msg;
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_last_error() -> *mut c_char {
    let msg = LAST_ERR
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .unwrap()
        .clone();
    CString::new(msg).map_or(std::ptr::null_mut(), |c| c.into_raw())
}

enum VmCmd {
    Boot {
        system_dir: String,
        data_dir: String,
        open_target: String,
        w: i32,
        h: i32,
        dpi: i32,
        locale: String,
        tz: String,
        reply: std::sync::mpsc::SyncSender<i32>,
    },
    Open {
        arg: String,
        is_host_file: bool,
        reply: std::sync::mpsc::SyncSender<i32>,
    },
    Step {
        ms: f64,
        reply: std::sync::mpsc::SyncSender<f64>,
    },
    Touch(i32, f32, f32),
    Key(i32, i32, i32),
    Text(String),
    MemoryWarning,
    Sync,
}

static VM_TX: OnceLock<std::sync::mpsc::Sender<VmCmd>> = OnceLock::new();

static VM_EXITED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn vm_tx() -> &'static std::sync::mpsc::Sender<VmCmd> {
    VM_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<VmCmd>();
        std::thread::Builder::new()
            .name("tinydroid-vm".into())
            .stack_size(8 << 20)
            .spawn(move || {
                let mut state: Option<RuntimeState> = None;
                let mut next_wait = std::time::Duration::from_millis(16);
                loop {
                    let first = if state.as_ref().is_some_and(|rt| rt.machine.is_some()) {
                        rx.recv_timeout(next_wait).ok()
                    } else {
                        rx.recv().ok()
                    };
                    let mut cmds = Vec::new();
                    if let Some(c) = first {
                        cmds.push(c);
                    }
                    while let Ok(c) = rx.try_recv() {
                        cmds.push(c);
                    }
                    for cmd in cmds {
                        match cmd {
                            VmCmd::Boot {
                                system_dir,
                                data_dir,
                                open_target,
                                w,
                                h,
                                dpi,
                                locale,
                                tz,
                                reply,
                            } => {
                                VM_EXITED.store(false, std::sync::atomic::Ordering::Relaxed);
                                let mut rt = RuntimeState {
                                    system_dir,
                                    data_dir,
                                    w,
                                    h,
                                    dpi,
                                    locale,
                                    tz,
                                    bound_apks: Vec::new(),
                                    machine: None,
                                };
                                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    rt.boot(&open_target)
                                }));
                                let rc = match res {
                                    Ok(Ok(())) => {
                                        write_log("[boot] OK");
                                        set_last_error(String::new());
                                        state = Some(rt);
                                        0
                                    }
                                    Ok(Err(e)) => {
                                        write_log(&format!("[boot] error: {e}"));
                                        set_last_error(e);
                                        -1
                                    }
                                    Err(payload) => {
                                        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                                            (*s).to_string()
                                        } else if let Some(s) = payload.downcast_ref::<String>() {
                                            s.clone()
                                        } else {
                                            "unknown rust panic during boot".to_string()
                                        };
                                        write_log(&format!("[boot] panic: {msg}"));
                                        set_last_error(format!("panic: {msg}"));
                                        -1
                                    }
                                };
                                next_wait = std::time::Duration::from_millis(0);
                                let _ = reply.send(rc);
                            }
                            VmCmd::Open {
                                arg,
                                is_host_file,
                                reply,
                            } => {
                                VM_EXITED.store(false, std::sync::atomic::Ordering::Relaxed);
                                let rc = if let Some(rt) = state.as_mut() {
                                    let target = if is_host_file && !arg.is_empty() {
                                        let fname = std::path::Path::new(&arg)
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("app.apk");
                                        let guest = format!("/data/local/tmp/{fname}");
                                        rt.bound_apks.retain(|x| x.0 != guest);
                                        rt.bound_apks.push((guest.clone(), arg));
                                        guest
                                    } else {
                                        arg
                                    };
                                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        rt.boot(&target)
                                    })) {
                                        Ok(Ok(())) => 0,
                                        Ok(Err(e)) => {
                                            write_log(&format!("[open] error: {e}"));
                                            set_last_error(e);
                                            -1
                                        }
                                        Err(_) => {
                                            write_log("[open] panic during open");
                                            -1
                                        }
                                    }
                                } else {
                                    -1
                                };
                                next_wait = std::time::Duration::from_millis(0);
                                let _ = reply.send(rc);
                            }
                            VmCmd::Step { reply, .. } => {
                                let _ = reply.send(if VM_EXITED.load(std::sync::atomic::Ordering::Relaxed) {
                                    -1.0
                                } else {
                                    16.0
                                });
                            }
                            VmCmd::Touch(action, x, y) => {
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if let Some(rt) = state.as_mut() {
                                        if let Some(m) = rt.machine.as_mut() {
                                            m.touch(action, x, y);
                                        }
                                    }
                                }));
                                next_wait = std::time::Duration::from_millis(0);
                            }
                            VmCmd::Key(action, code, meta) => {
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if let Some(rt) = state.as_mut() {
                                        if let Some(m) = rt.machine.as_mut() {
                                            m.key(action, code, meta);
                                        }
                                    }
                                }));
                                next_wait = std::time::Duration::from_millis(0);
                            }
                            VmCmd::Text(s) => {
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if let Some(rt) = state.as_mut() {
                                        if let Some(m) = rt.machine.as_mut() {
                                            m.text(&s);
                                        }
                                    }
                                }));
                                next_wait = std::time::Duration::from_millis(0);
                            }
                            VmCmd::MemoryWarning => {
                                if let Some(rt) = state.as_mut() {
                                    if let Some(m) = rt.machine.as_mut() {
                                        m.vm.gc(true);
                                        m.vm.trim_memory();
                                        m.vm.ext.files.fs.reclaim(true, 10_000_000);
                                        m.vm.ext.files.fs.sync();
                                    }
                                }
                            }
                            VmCmd::Sync => {
                                if let Some(rt) = state.as_mut() {
                                    if let Some(m) = rt.machine.as_mut() {
                                        m.vm.ext.files.fs.sync();
                                    }
                                }
                            }
                        }
                    }

                    if let Some(rt) = state.as_mut() {
                        if rt.machine.is_some() {
                            let step_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> u64 {
                                let m = rt.machine.as_mut().unwrap();
                                let d = m.step(10_000_000);
                                let mut next_open: Option<String> = None;
                                for ev in m.events() {
                                    match ev {
                                        Event::Open(s) => next_open = Some(s),
                                        Event::Home => next_open = Some(String::new()),
                                        Event::Keyboard(b) => queues()
                                            .lock()
                                            .unwrap()
                                            .events
                                            .push_back(format!("keyboard {}", b as i32)),
                                        Event::Crash(s) => {
                                            write_log(&format!("[app crash] {s}"));
                                            queues()
                                                .lock()
                                                .unwrap()
                                                .events
                                                .push_back(format!("crash {s}"));
                                        }
                                        _ => {}
                                    }
                                }
                                let exited = m.vm.exit_code.is_some();
                                if let Some(target) = next_open {
                                    write_log(&format!("[open] switching to {target:?}"));
                                    if let Err(e) = rt.boot(&target) {
                                        write_log(&format!("[open] failed: {e}"));
                                        set_last_error(e);
                                        VM_EXITED.store(true, std::sync::atomic::Ordering::Relaxed);
                                        return 16_000_000;
                                    }
                                    return 0;
                                }
                                if exited {
                                    VM_EXITED.store(true, std::sync::atomic::Ordering::Relaxed);
                                    return 16_000_000;
                                }
                                d
                            }));
                            next_wait = match step_res {
                                Ok(d) if d == u64::MAX => std::time::Duration::from_millis(16),
                                Ok(d) => std::time::Duration::from_nanos(d.min(16_000_000)),
                                Err(_) => {
                                    write_log("[step] caught panic");
                                    queues()
                                        .lock()
                                        .unwrap()
                                        .events
                                        .push_back("crash step panic (cek tinydroid.log)".into());
                                    VM_EXITED.store(true, std::sync::atomic::Ordering::Relaxed);
                                    std::time::Duration::from_millis(16)
                                }
                            };
                        }
                    }
                }
            })
            .expect("spawn tinydroid-vm thread");
        tx
    })
}

unsafe fn cstr<'a>(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_boot(
    system_dir: *const c_char,
    data_dir: *const c_char,
    open_target: *const c_char,
    w: i32,
    h: i32,
    dpi: i32,
    locale: *const c_char,
    tz: *const c_char,
) -> i32 {
    {
        let mut q = queues().lock().unwrap();
        *q = SharedQueues::new(w, h);
    }
    let sys = cstr(system_dir);
    let data = cstr(data_dir);
    init_log_file(&data);
    install_signal_handlers();
    std::panic::set_hook(Box::new(|info| {
        write_log(&format!("[PANIC] {info}"));
    }));
    write_log(&format!("[boot] system_dir={sys} data_dir={data} w={w} h={h} dpi={dpi}"));
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let _ = vm_tx().send(VmCmd::Boot {
        system_dir: sys,
        data_dir: data,
        open_target: cstr(open_target),
        w,
        h,
        dpi,
        locale: cstr(locale),
        tz: cstr(tz),
        reply,
    });
    rx.recv().unwrap_or(-1)
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_open(guest_or_host_apk: *const c_char, is_host_file: bool) -> i32 {
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let _ = vm_tx().send(VmCmd::Open {
        arg: cstr(guest_or_host_apk),
        is_host_file,
        reply,
    });
    rx.recv().unwrap_or(-1)
}

/// Non-blocking status check for CADisplayLink; actual stepping runs asynchronously on tinydroid-vm.
#[no_mangle]
pub extern "C" fn tinydroid_ios_step(_ms: f64) -> f64 {
    if VM_EXITED.load(std::sync::atomic::Ordering::Relaxed) {
        -1.0
    } else {
        16.0
    }
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_touch(action: i32, x: f32, y: f32) {
    let _ = vm_tx().send(VmCmd::Touch(action, x, y));
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_key(action: i32, code: i32, meta: i32) {
    let _ = vm_tx().send(VmCmd::Key(action, code, meta));
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_text(utf8: *const c_char) {
    let _ = vm_tx().send(VmCmd::Text(cstr(utf8)));
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_memory_warning() {
    let _ = vm_tx().send(VmCmd::MemoryWarning);
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_sync() {
    let _ = vm_tx().send(VmCmd::Sync);
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_copy_frame(out_rgba: *mut u8, max_bytes: usize, out_w: *mut i32, out_h: *mut i32) -> bool {
    let mut q = queues().lock().unwrap();
    if !q.frame_dirty {
        return false;
    }
    if !out_w.is_null() {
        *out_w = q.frame_w;
    }
    if !out_h.is_null() {
        *out_h = q.frame_h;
    }
    let n = q.frame_buf.len().min(max_bytes);
    if !out_rgba.is_null() && n > 0 {
        std::ptr::copy_nonoverlapping(q.frame_buf.as_ptr(), out_rgba, n);
    }
    q.frame_dirty = false;
    true
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_set_audio_listening(on: bool) {
    queues().lock().unwrap().audio_listening = on;
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_drain_audio(out_pcm: *mut i16, max_samples: usize) -> usize {
    if out_pcm.is_null() || max_samples == 0 {
        return 0;
    }
    let mut q = queues().lock().unwrap();
    let n = q.audio_buf.len().min(max_samples);
    for i in 0..n {
        if let Some(s) = q.audio_buf.pop_front() {
            *out_pcm.add(i) = s;
        }
    }
    n
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_poll_web_cmd() -> *mut c_char {
    let cmd = queues().lock().unwrap().web_out.pop_front();
    match cmd.and_then(|s| CString::new(s).ok()) {
        Some(c) => c.into_raw(),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_web_reply(page: u32, json: *const c_char) {
    let s = cstr(json);
    queues().lock().unwrap().web_in.push_back((page, s));
}

#[no_mangle]
pub extern "C" fn tinydroid_ios_poll_event() -> *mut c_char {
    let ev = queues().lock().unwrap().events.pop_front();
    match ev.and_then(|s| CString::new(s).ok()) {
        Some(c) => c.into_raw(),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn tinydroid_ios_free_str(p: *mut c_char) {
    if !p.is_null() {
        drop(CString::from_raw(p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_bridge_roundtrip() {
        let mut host = IosHost::new();
        assert!(host.web("open 1"));
        let cmd_ptr = tinydroid_ios_poll_web_cmd();
        assert!(!cmd_ptr.is_null());
        let cmd = unsafe { CStr::from_ptr(cmd_ptr).to_string_lossy().into_owned() };
        unsafe { tinydroid_ios_free_str(cmd_ptr) };
        assert_eq!(cmd, "open 1");

        let reply = CString::new("{\"method\":\"Tinydroid.ready\"}").unwrap();
        unsafe { tinydroid_ios_web_reply(1, reply.as_ptr()) };
        assert_eq!(
            host.web_said(),
            Some((1, "{\"method\":\"Tinydroid.ready\"}".to_string()))
        );
    }

    #[test]
    fn framebuffer_and_audio_queues() {
        {
            let mut q = queues().lock().unwrap();
            *q = SharedQueues::new(4, 4);
        }
        let mut host = IosHost::new();
        let all = IRect { l: 0, t: 0, r: 4, b: 4 };
        let px = vec![0xFFu8; 4 * 4 * 4];
        host.show(&all, &all, &px, 16, false);

        let mut out = vec![0u8; 64];
        let mut w = 0;
        let mut h = 0;
        assert!(unsafe { tinydroid_ios_copy_frame(out.as_mut_ptr(), out.len(), &mut w, &mut h) });
        assert_eq!((w, h), (4, 4));
        assert_eq!(out[0], 0xFF);
        assert!(!unsafe { tinydroid_ios_copy_frame(out.as_mut_ptr(), out.len(), &mut w, &mut h) });

        tinydroid_ios_set_audio_listening(true);
        assert!(host.listening());
        host.audio(&[100, -100, 200, -200]);
        let mut pcm = [0i16; 8];
        let n = unsafe { tinydroid_ios_drain_audio(pcm.as_mut_ptr(), pcm.len()) };
        assert_eq!(n, 4);
        assert_eq!(&pcm[..4], &[100, -100, 200, -200]);
    }

    #[test]
    fn socket_lifecycle() {
        let mut host = IosHost::new();
        let ips = host.resolve("127.0.0.1").unwrap();
        assert!(!ips.is_empty());
        let s = host.net_socket(2, 1).unwrap();
        let _ = host.net_poll(s);
        host.net_close(s);
    }
}
