//! iOS Sandbox Filesystem & Virtual Memory (`Fs` implementation).
//!
//! Solves iOS sandbox & XNU virtual-memory constraints:
//! - Maps `/system`, `/apex`, `/vendor`, `/product` to the read-only app bundle.
//! - Maps `/data`, `/storage`, `/sdcard` to the writable app Documents directory.
//! - Implements `mmap`/`munmap`/`mprotect`/`madvise` without `SIGSEGV` page-fault
//!   compression (`cold.rs`), avoiding Mach exception / Jetsam conflicts.
//! - Caps or falls back gracefully on multi-GB `PROT_NONE` pointer-compression
//!   reservations (e.g., Flutter/Dart, V8) when iOS limits virtual address space.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use tinydroid_core::vfs::*;

const MAP_FIXED: i32 = 0x10;
const MAP_ANONYMOUS: i32 = if cfg!(any(target_os = "macos", target_os = "ios")) { 0x1000 } else { 0x20 };
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const PROT_EXEC: i32 = 4;

struct OpenFile {
    file: File,
    writable: bool,
    append: bool,
}

#[derive(Clone, Copy)]
struct MappedRegion {
    len: usize,
}

pub struct IosFs {
    system_root: PathBuf,
    data_root: PathBuf,
    open: Vec<Option<OpenFile>>,
    maps: BTreeMap<usize, MappedRegion>,
    bound: HashMap<String, PathBuf>,
    links: HashMap<String, String>,
}

impl IosFs {
    pub fn new(system_root: &str, data_root: &str) -> Result<Self, String> {
        let sys = PathBuf::from(system_root);
        let data = PathBuf::from(data_root);
        for sub in [
            "data",
            "data/data",
            "data/app",
            "data/local",
            "data/local/tmp",
            "data/misc",
            "data/user",
            "data/user/0",
            "data/user_de",
            "data/user_de/0",
            "data/system",
            "data/cache",
            "storage",
            "storage/emulated",
            "storage/emulated/0",
            "mnt",
        ] {
            let p = data.join(sub);
            if !p.exists() {
                fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            }
        }
        Ok(Self {
            system_root: sys,
            data_root: data,
            open: Vec::new(),
            maps: BTreeMap::new(),
            bound: HashMap::new(),
            links: HashMap::new(),
        })
    }

    pub fn bind_apk(&mut self, guest_path: &str, host_path: &str) {
        self.bound.insert(norm(guest_path), PathBuf::from(host_path));
    }

    pub fn map_system(&mut self, p: &str) -> Option<&'static [u8]> {
        let h = self.open(p, 0, 0).ok()?;
        let n = self.fstat(h).ok()?.size as usize;
        let ptr = self.map(h, 0, n, false, true).ok()?;
        self.close(h);
        Some(unsafe { std::slice::from_raw_parts(ptr, n) })
    }

    fn resolve_guest(&self, p: &str) -> String {
        let mut p = norm(p);
        for _ in 0..4 {
            if let Some(t) = self.links.get(&p) {
                p = if t.starts_with('/') {
                    t.clone()
                } else {
                    let dir = p.rsplit_once('/').map_or("", |x| x.0);
                    norm(&format!("{dir}/{t}"))
                };
            } else {
                break;
            }
        }
        if let Some(rest) = p.strip_prefix("/sdcard") {
            p = format!("/storage/emulated/0{rest}");
        }
        p
    }

    fn is_ro(p: &str) -> bool {
        p == "/system"
            || p.starts_with("/system/")
            || p.starts_with("/apex")
            || p.starts_with("/vendor")
            || p.starts_with("/product")
    }

    fn host_path(&self, guest: &str) -> (PathBuf, bool) {
        let g = self.resolve_guest(guest);
        if let Some(b) = self.bound.get(&g) {
            return (b.clone(), true);
        }
        let rel = g.trim_start_matches('/');
        if Self::is_ro(&g) {
            (self.system_root.join(rel), true)
        } else {
            (self.data_root.join(rel), false)
        }
    }

    fn add_handle(&mut self, f: OpenFile) -> u32 {
        if let Some(idx) = self.open.iter().position(|x| x.is_none()) {
            self.open[idx] = Some(f);
            idx as u32
        } else {
            self.open.push(Some(f));
            (self.open.len() - 1) as u32
        }
    }

    fn get_handle(&mut self, h: u32) -> Result<&mut OpenFile, i32> {
        self.open
            .get_mut(h as usize)
            .and_then(|x| x.as_mut())
            .ok_or(EBADF)
    }

    fn map_err(e: std::io::Error) -> i32 {
        e.raw_os_error().unwrap_or(EACCES)
    }

    fn to_stat(m: &fs::Metadata) -> Stat {
        let mode = if m.is_dir() {
            S_DIR | (m.mode() & 0o777)
        } else if m.file_type().is_symlink() {
            S_LNK | 0o777
        } else {
            S_REG | (m.mode() & 0o777)
        };
        Stat {
            mode,
            size: m.len(),
            mtime: m.mtime() * 1000,
            ino: m.ino(),
            nlink: m.nlink() as u32,
        }
    }

    fn to_libc_prot(prot: i32) -> libc::c_int {
        let mut p = 0;
        if prot & PROT_READ != 0 {
            p |= libc::PROT_READ;
        }
        if prot & PROT_WRITE != 0 {
            p |= libc::PROT_WRITE;
        }
        // On iOS W^X: never request PROT_EXEC on writable anonymous/app memory
        // unless it is a read-only system mapping; interpreter does not need PROT_EXEC.
        if prot & PROT_EXEC != 0 && (prot & PROT_WRITE == 0) {
            p |= libc::PROT_READ;
        }
        p
    }
}

impl Fs for IosFs {
    fn open(&mut self, path: &str, flags: i32, mode: u32) -> Result<u32, i32> {
        let (hp, ro) = self.host_path(path);
        let acc = flags & 3;
        let write = acc == 1 || acc == 2;
        if ro && (write || (flags & (O_CREAT | O_TRUNC) != 0)) {
            return Err(EROFS);
        }
        let mut opts = OpenOptions::new();
        opts.read(acc == 0 || acc == 2);
        opts.write(write);
        if flags & O_CREAT != 0 {
            opts.create(true);
        }
        if flags & O_EXCL != 0 {
            opts.create_new(true);
        }
        if flags & O_TRUNC != 0 {
            opts.truncate(true);
        }
        if flags & O_APPEND != 0 {
            opts.append(true);
        }
        let file = opts.open(&hp).map_err(Self::map_err)?;
        if flags & O_CREAT != 0 && mode != 0 {
            let _ = fs::set_permissions(&hp, fs::Permissions::from_mode(mode & 0o777));
        }
        Ok(self.add_handle(OpenFile {
            file,
            writable: write,
            append: flags & O_APPEND != 0,
        }))
    }

    fn close(&mut self, h: u32) {
        if let Some(slot) = self.open.get_mut(h as usize) {
            *slot = None;
        }
    }

    fn read(&mut self, h: u32, off: u64, b: &mut [u8]) -> Result<usize, i32> {
        let f = self.get_handle(h)?;
        f.file.seek(SeekFrom::Start(off)).map_err(Self::map_err)?;
        f.file.read(b).map_err(Self::map_err)
    }

    fn write(&mut self, h: u32, off: u64, b: &[u8]) -> Result<usize, i32> {
        let f = self.get_handle(h)?;
        if !f.writable {
            return Err(EBADF);
        }
        if !f.append {
            f.file.seek(SeekFrom::Start(off)).map_err(Self::map_err)?;
        }
        f.file.write(b).map_err(Self::map_err)
    }

    fn fstat(&mut self, h: u32) -> Result<Stat, i32> {
        let f = self.get_handle(h)?;
        let m = f.file.metadata().map_err(Self::map_err)?;
        Ok(Self::to_stat(&m))
    }

    fn stat(&mut self, path: &str, follow: bool) -> Result<Stat, i32> {
        let (hp, _) = self.host_path(path);
        let m = if follow {
            fs::metadata(&hp)
        } else {
            fs::symlink_metadata(&hp)
        }
        .map_err(Self::map_err)?;
        Ok(Self::to_stat(&m))
    }

    fn truncate(&mut self, h: u32, len: u64) -> Result<(), i32> {
        let f = self.get_handle(h)?;
        if !f.writable {
            return Err(EBADF);
        }
        f.file.set_len(len).map_err(Self::map_err)
    }

    fn list(&mut self, path: &str) -> Result<Vec<String>, i32> {
        let (hp, _) = self.host_path(path);
        let rd = fs::read_dir(&hp).map_err(Self::map_err)?;
        let mut out = Vec::new();
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                out.push(name.to_string());
            }
        }
        Ok(out)
    }

    fn mkdir(&mut self, path: &str) -> Result<(), i32> {
        let (hp, ro) = self.host_path(path);
        if ro {
            return Err(EROFS);
        }
        fs::create_dir(&hp).map_err(Self::map_err)
    }

    fn remove(&mut self, path: &str, dir: Option<bool>) -> Result<(), i32> {
        let (hp, ro) = self.host_path(path);
        if ro {
            return Err(EROFS);
        }
        match dir {
            Some(true) => fs::remove_dir(&hp),
            Some(false) => fs::remove_file(&hp),
            None => {
                if hp.is_dir() {
                    fs::remove_dir(&hp)
                } else {
                    fs::remove_file(&hp)
                }
            }
        }
        .map_err(Self::map_err)
    }

    fn rename(&mut self, a: &str, b: &str) -> Result<(), i32> {
        let (ha, roa) = self.host_path(a);
        let (hb, rob) = self.host_path(b);
        if roa || rob {
            return Err(EROFS);
        }
        fs::rename(&ha, &hb).map_err(Self::map_err)
    }

    fn set_mode(&mut self, p: &str, mode: u32) -> Result<(), i32> {
        let (hp, ro) = self.host_path(p);
        if ro {
            return Err(EROFS);
        }
        fs::set_permissions(&hp, fs::Permissions::from_mode(mode & 0o777)).map_err(Self::map_err)
    }

    fn map(&mut self, h: u32, off: u64, len: usize, write: bool, shared: bool) -> Result<*mut u8, i32> {
        if len == 0 {
            return Err(EINVAL);
        }
        let f = self.get_handle(h)?;
        let fd = f.file.as_raw_fd();
        let prot = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
        let flags = if shared { libc::MAP_SHARED } else { libc::MAP_PRIVATE };
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd, off as libc::off_t) };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(EINVAL));
        }
        self.maps.insert(ptr as usize, MappedRegion { len });
        Ok(ptr as *mut u8)
    }

    fn unmap(&mut self, p: *mut u8, len: usize) {
        if !p.is_null() && len > 0 {
            self.maps.remove(&(p as usize));
            unsafe { libc::munmap(p as *mut libc::c_void, len) };
        }
    }

    fn mmap(&mut self, a: u64, n: usize, prot: i32, flags: i32, h: Option<u32>, off: u64) -> Result<u64, i32> {
        if n == 0 {
            return Err(EINVAL);
        }
        let anon = flags & MAP_ANONYMOUS != 0 || h.is_none();
        let fixed = flags & MAP_FIXED != 0;
        let fd = match h {
            Some(id) if !anon => self.get_handle(id)?.file.as_raw_fd(),
            _ => -1,
        };
        let mut lflags = if (flags & 0x0f) == 1 {
            libc::MAP_SHARED
        } else {
            libc::MAP_PRIVATE
        };
        if anon {
            lflags |= libc::MAP_ANON;
        }
        if fixed {
            lflags |= libc::MAP_FIXED;
        }
        let lprot = Self::to_libc_prot(prot);
        let addr = if a == 0 { std::ptr::null_mut() } else { a as *mut libc::c_void };
        let ptr = unsafe { libc::mmap(addr, n, lprot, lflags, fd, off as libc::off_t) };
        if ptr == libc::MAP_FAILED {
            // iOS virtual address space fallback: if a runtime (Dart/V8) tries to reserve
            // a multi-GB PROT_NONE arena, retry with a 256 MiB reservation if possible.
            if anon && !fixed && prot == 0 && n > (256 << 20) {
                let ptr2 = unsafe {
                    libc::mmap(std::ptr::null_mut(), 256 << 20, lprot, lflags, -1, 0)
                };
                if ptr2 != libc::MAP_FAILED {
                    self.maps.insert(ptr2 as usize, MappedRegion { len: 256 << 20 });
                    return Ok(ptr2 as u64);
                }
            }
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(12));
        }
        self.maps.insert(ptr as usize, MappedRegion { len: n });
        Ok(ptr as u64)
    }

    fn munmap(&mut self, a: u64, n: usize) {
        if a != 0 && n > 0 {
            self.maps.remove(&(a as usize));
            unsafe { libc::munmap(a as *mut libc::c_void, n) };
        }
    }

    fn mprotect(&mut self, a: u64, n: usize, p: i32) {
        if a != 0 && n > 0 {
            unsafe { libc::mprotect(a as *mut libc::c_void, n, Self::to_libc_prot(p)) };
        }
    }

    fn madvise(&mut self, a: u64, n: usize, k: i32) {
        if a != 0 && n > 0 && k == 4 {
            // MADV_DONTNEED -> on Darwin/iOS use MADV_FREE to release dirty pages cleanly
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let advice = libc::MADV_FREE;
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let advice = libc::MADV_DONTNEED;
            unsafe { libc::madvise(a as *mut libc::c_void, n, advice) };
        }
    }

    fn zero(&mut self, a: u64, n: usize) -> bool {
        if a == 0 || n == 0 {
            return false;
        }
        unsafe {
            let ptr = libc::mmap(
                a as *mut libc::c_void,
                n,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            );
            ptr != libc::MAP_FAILED
        }
    }

    fn forget(&mut self, d: &'static [u8]) {
        if !d.is_empty() {
            unsafe {
                libc::madvise(
                    d.as_ptr() as *mut libc::c_void,
                    d.len(),
                    libc::MADV_DONTNEED,
                );
            }
        }
    }

    fn sync(&mut self) {
        for slot in self.open.iter_mut().flatten() {
            if slot.writable {
                let _ = slot.file.sync_data();
            }
        }
    }
}

impl Drop for IosFs {
    fn drop(&mut self) {
        self.sync();
        let regions: Vec<(usize, usize)> = self.maps.iter().map(|(&a, r)| (a, r.len)).collect();
        for (a, len) in regions {
            unsafe { libc::munmap(a as *mut libc::c_void, len) };
        }
        self.maps.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dirs(tag: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("tinydroid_ios_fs_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sys = base.join("bundle");
        let data = base.join("docs");
        fs::create_dir_all(sys.join("system/framework")).unwrap();
        fs::create_dir_all(&data).unwrap();
        (sys, data)
    }

    #[test]
    fn rw_sdcard_and_ro_system() {
        let (sys, data) = temp_dirs("rw");
        fs::write(sys.join("system/framework/test.dex"), b"dex\n035\0").unwrap();

        let mut f = IosFs::new(sys.to_str().unwrap(), data.to_str().unwrap()).unwrap();

        // Read-only system enforcement
        assert_eq!(f.open("/system/framework/test.dex", 2 | O_CREAT, 0o644).unwrap_err(), EROFS);
        assert_eq!(f.mkdir("/system/newdir").unwrap_err(), EROFS);
        assert_eq!(f.remove("/system/framework/test.dex", None).unwrap_err(), EROFS);

        // Read from /system works
        let sh = f.open("/system/framework/test.dex", 0, 0).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(f.read(sh, 0, &mut buf).unwrap(), 8);
        assert_eq!(&buf, b"dex\n035\0");
        f.close(sh);

        // Write & read via /sdcard -> /storage/emulated/0
        let h = f.open("/sdcard/hello.txt", 2 | O_CREAT | O_TRUNC, 0o644).unwrap();
        assert_eq!(f.write(h, 0, b"tinydroid-ios").unwrap(), 13);
        f.close(h);

        let st = f.stat("/storage/emulated/0/hello.txt", true).unwrap();
        assert_eq!(st.size, 13);

        let _ = fs::remove_dir_all(sys.parent().unwrap());
    }

    #[test]
    fn mmap_and_zero_without_sigsegv() {
        let (sys, data) = temp_dirs("mmap");
        let mut f = IosFs::new(sys.to_str().unwrap(), data.to_str().unwrap()).unwrap();

        let addr = f.mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | 2, None, 0).unwrap();
        assert_ne!(addr, 0);
        unsafe {
            std::ptr::write_bytes(addr as *mut u8, 0xAB, 4096);
            assert_eq!(*(addr as *const u8), 0xAB);
        }
        assert!(f.zero(addr, 4096));
        unsafe {
            assert_eq!(*(addr as *const u8), 0);
        }
        f.munmap(addr, 4096);

        let _ = fs::remove_dir_all(sys.parent().unwrap());
    }
}
