//! 帧率上限变量定位：已知 RVA 优先，特征码扫描兜底。
//!
//! Unity 为 `Application.targetFrameRate` 生成的 getter/setter 形如：
//!
//! ```text
//! 8B 05 xx xx xx xx        mov eax, [rip+disp]   ; getter
//! C3                       ret
//! CC × 9                   对齐填充
//! 89 0D xx xx xx xx        mov [rip+disp], ecx   ; setter
//! C3                       ret
//! ```
//!
//! 从 getter 的 RIP 相对位移即可反算出全局变量地址。

#[cfg(target_os = "windows")]
use super::process::read_u32;
#[cfg(target_os = "windows")]
use super::Method;

/// 已知偏移（UnityPlayer.dll 基址 + RVA）。
pub const KNOWN_RVA: u64 = 0x1E01E60;
/// 值域护栏：像帧率上限的整数范围。
pub const CAP_MIN: u32 = 20;
pub const CAP_MAX: u32 = 1000;

pub fn looks_like_cap(v: u32) -> bool {
    (CAP_MIN..=CAP_MAX).contains(&v)
}

/// 在一段模块镜像中扫描 getter/setter 特征，返回 (匹配处偏移, 目标偏移)。
/// `chunk_base` 是该段在模块内的起始偏移，用于把 RIP 位移换算成模块内偏移。
pub fn scan_chunk(buf: &[u8], chunk_base: u64) -> Option<(u64, u64)> {
    if buf.len() < 23 {
        return None;
    }
    for i in 0..=buf.len() - 23 {
        if buf[i] != 0x8B || buf[i + 1] != 0x05 || buf[i + 6] != 0xC3 {
            continue;
        }
        if buf[i + 7..i + 16].iter().any(|&b| b != 0xCC) {
            continue;
        }
        if buf[i + 16] != 0x89 || buf[i + 17] != 0x0D || buf[i + 22] != 0xC3 {
            continue;
        }
        let disp = i32::from_le_bytes([buf[i + 2], buf[i + 3], buf[i + 4], buf[i + 5]]);
        let insn = chunk_base + i as u64;
        let target = (insn + 6).wrapping_add(disp as i64 as u64);
        return Some((insn, target));
    }
    None
}

/// 读取远程模块的 SizeOfImage（PE 头），并做合理性校验。
///
/// 扫描边界直接用镜像自身的大小，不再用固定常量。C 参考实现里 `0x6000000` 的上限是实测
/// 镜像（`0x20B6000` = 34,299,904 B）的 2.9 倍，`0x2200000` 的兜底则是它向上取整到 2MB
/// 的结果——两者都只是对镜像大小的估算。直接读 PE 头更准，也能避免把扫描延伸到相邻模块
/// 的页里（那会扫到别人的代码、反算出无效目标）。
#[cfg(target_os = "windows")]
fn image_size(handle: isize, base: u64) -> Option<u64> {
    unsafe {
        let mut dos = [0u8; 64];
        let mut got = 0usize;
        let ok = windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            handle as _,
            base as *const _,
            dos.as_mut_ptr() as *mut _,
            64,
            &mut got,
        );
        if ok == 0 || got < 64 || &dos[0..2] != b"MZ" {
            return None;
        }
        let e_lfanew = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]) as u64;
        // IMAGE_NT_HEADERS64: Signature(4) + FileHeader(20) + OptionalHeader 中 SizeOfImage 位于 +0x38
        let mut nt = [0u8; 0x60];
        let ok = windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            handle as _,
            (base + e_lfanew) as *const _,
            nt.as_mut_ptr() as *mut _,
            nt.len(),
            &mut got,
        );
        if ok == 0 || got < nt.len() || &nt[0..4] != b"PE\0\0" {
            return None;
        }
        let size = u32::from_le_bytes([nt[0x38], nt[0x39], nt[0x3A], nt[0x3B]]) as u64;
        // SizeOfImage 必须页对齐。上下界只是挡 PE 头损坏算出的离谱长度，不是扫描预算。
        if size < 0x1000 || size > 0x4000_0000 || size % 0x1000 != 0 {
            return None;
        }
        Some(size)
    }
}

/// 定位帧率变量绝对地址。先试已知 RVA，失败则按镜像范围做特征码扫描。
#[cfg(target_os = "windows")]
pub fn locate(handle: isize, base: u64) -> Option<(u64, Method)> {
    // 1) 已知偏移
    if let Some(v) = read_u32(handle, base + KNOWN_RVA) {
        if looks_like_cap(v) {
            return Some((base + KNOWN_RVA, Method::Known));
        }
    }

    // 2) 特征码扫描（1MB 分块，块间重叠 31 字节防止跨块漏配）
    //    边界 = 模块自身的 SizeOfImage。读不到 PE 头就放弃扫描：连镜像多大都不知道，
    //    盲扫一段凑出来的长度只会读到相邻模块里去。
    let Some(size) = image_size(handle, base) else {
        return None;
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < size {
        let want = ((size - off).min(buf.len() as u64)) as usize;
        let mut got = 0usize;
        let ok = unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
                handle as _,
                (base + off) as *const _,
                buf.as_mut_ptr() as *mut _,
                want,
                &mut got,
            )
        };
        if ok == 0 || got < 32 {
            break;
        }
        if let Some((_, target)) = scan_chunk(&buf[..got], off) {
            if let Some(v) = read_u32(handle, base + target) {
                if looks_like_cap(v) {
                    return Some((base + target, Method::Signature));
                }
            }
        }
        if got < buf.len() {
            break;
        }
        off += got as u64 - 31;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_pattern(disp: i32) -> Vec<u8> {
        let mut v = vec![0x8B, 0x05];
        v.extend_from_slice(&disp.to_le_bytes());
        v.push(0xC3);
        v.extend_from_slice(&[0xCC; 9]);
        v.push(0x89);
        v.push(0x0D);
        v.extend_from_slice(&disp.to_le_bytes());
        v.push(0xC3);
        v
    }

    #[test]
    fn guard_range() {
        assert!(!looks_like_cap(0));
        assert!(!looks_like_cap(19));
        assert!(looks_like_cap(20));
        assert!(looks_like_cap(60));
        assert!(looks_like_cap(1000));
        assert!(!looks_like_cap(1001));
    }

    #[test]
    fn scan_finds_pattern_and_computes_target() {
        let mut buf = vec![0x90; 64];
        let disp = 0x1234i32;
        buf[10..10 + 23].copy_from_slice(&build_pattern(disp));
        let (insn, target) = scan_chunk(&buf, 0x1000).unwrap();
        assert_eq!(insn, 0x1000 + 10);
        assert_eq!(target, 0x1000 + 10 + 6 + disp as u64);
    }

    #[test]
    fn scan_rejects_broken_padding() {
        let mut buf = vec![0x90; 64];
        let mut pat = build_pattern(0x100);
        pat[8] = 0x90; // 破坏一个 CC
        buf[10..10 + 23].copy_from_slice(&pat);
        assert!(scan_chunk(&buf, 0).is_none());
    }

    #[test]
    fn negative_displacement() {
        let mut buf = vec![0x90; 64];
        buf[10..10 + 23].copy_from_slice(&build_pattern(-0x50));
        let (insn, target) = scan_chunk(&buf, 0x2000).unwrap();
        assert_eq!(target, insn + 6 - 0x50);
    }
}
