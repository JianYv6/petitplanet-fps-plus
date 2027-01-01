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

/// 从块内 `from` 索引起寻找 getter/setter 相邻模式，并校验 setter 的 RIP 相对位移指向同一地址。
/// `chunk_base` 是块起始相对模块的偏移，返回 (块内偏移, 相对模块基址的目标地址偏移)。
fn next_match(buf: &[u8], chunk_base: u64, from: usize) -> Option<(usize, u64)> {
    let len = buf.len();
    // 模式共 23 字节（i ..= i + 22），最后一个合法起点是 len - 23
    let last = len.checked_sub(23)?;
    if from > last { return None; }
    for i in from..=last {
        if buf[i] != 0x8B || buf[i + 1] != 0x05 || buf[i + 6] != 0xC3 {
            continue;
        }
        if buf[i + 7..i + 16].iter().any(|&b| b != 0xCC) {
            continue;
        }
        if buf[i + 16] != 0x89 || buf[i + 17] != 0x0D || buf[i + 22] != 0xC3 {
            continue;
        }
        let disp = i32::from_le_bytes([buf[i + 2], buf[i + 3], buf[i + 4], buf[i + 5]]) as i64;
        let target = ((chunk_base + i as u64 + 6) as i64).wrapping_add(disp) as u64;
        let disp2 = i32::from_le_bytes([buf[i + 18], buf[i + 19], buf[i + 20], buf[i + 21]]) as i64;
        let target2 = ((chunk_base + i as u64 + 22) as i64).wrapping_add(disp2) as u64;
        if target == target2 {
            return Some((i, target));
        }
    }
    None
}

/// 在块内寻找第一组 getter/setter 模式，返回 (指令偏移, 相对 chunk_base 的目标地址偏移)。
#[cfg(test)]
fn scan_chunk(buf: &[u8], chunk_base: u64) -> Option<(u64, u64)> {
    let (pos, target) = next_match(buf, chunk_base, 0)?;
    Some((chunk_base + pos as u64, target))
}
/// 从已读出的 DOS 头与 NT 头字节中解析 `SizeOfImage`（纯函数，便于单测覆盖真实 PE 布局）。
///
/// 布局偏移（`nt` 起点为 `PE\0\0` 签名）：
/// - `0x00..0x04` Signature，`0x04..0x18` IMAGE_FILE_HEADER（20 字节）；
/// - `0x18` 起为 IMAGE_OPTIONAL_HEADER64：`SectionAlignment` 在 `+0x20`（即 `nt` 的 `0x38`），
///   **`SizeOfImage` 在 OptionalHeader 的 `+0x38`（即 `nt` 的 `0x18 + 0x38 = 0x50`）**。
///
/// 曾误用 `nt[0x38]` 读成 `SectionAlignment`（恰好也是 `0x1000` 页对齐且等于最小下界），
/// 导致扫描范围只剩模块前 4KB 头部、永远定位不到目标。
fn parse_size_of_image(dos: &[u8], nt: &[u8]) -> Option<u64> {
    if dos.len() < 64 || &dos[0..2] != b"MZ" {
        return None;
    }
    if nt.len() < 0x54 || &nt[0..4] != b"PE\0\0" {
        return None;
    }
    let size = u32::from_le_bytes([nt[0x50], nt[0x51], nt[0x52], nt[0x53]]) as u64;
    // SizeOfImage 必须页对齐。上下界只是挡 PE 头损坏算出的离谱长度，不是扫描预算。
    if !(0x1000..=0x4000_0000).contains(&size) || !size.is_multiple_of(0x1000) {
        return None;
    }
    Some(size)
}

/// 读取远程模块的 SizeOfImage（PE 头），并做合理性校验。
///
/// 扫描边界直接用镜像自身的大小，不再用固定常量，避免把扫描延伸到相邻模块的页里。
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
        if ok == 0 || got < 64 {
            return None;
        }
        let e_lfanew = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]) as u64;
        let mut nt = [0u8; 0x60];
        let ok = windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            handle as _,
            (base + e_lfanew) as *const _,
            nt.as_mut_ptr() as *mut _,
            nt.len(),
            &mut got,
        );
        if ok == 0 || got < 0x54 {
            return None;
        }
        parse_size_of_image(&dos, &nt[..got])
    }
}

/// 校验一段代码字节中是否存在 RIP 相对寻址指令（getter/setter 的 mov 指令）引用 `target_va`。
/// 用来防止已知 RVA 在版本更新后指向无关全局整数：不仅数值像帧率，还必须确实有代码指令读写它。
fn has_ref_to_address(buf: &[u8], chunk_base_va: u64, target_va: u64) -> bool {
    if buf.len() < 6 {
        return false;
    }
    for i in 0..=buf.len() - 6 {
        let is_rip_mov = matches!(
            (buf[i], buf[i + 1]),
            (0x8B, 0x05) | (0x8B, 0x0D) | (0x8B, 0x15) | // mov eax/ecx/edx, [rip+disp]
            (0x89, 0x05) | (0x89, 0x0D) | (0x89, 0x15) // mov [rip+disp], eax/ecx/edx
        );
        if !is_rip_mov {
            continue;
        }
        let disp = i32::from_le_bytes([buf[i + 2], buf[i + 3], buf[i + 4], buf[i + 5]]) as i64;
        let insn_end_va = chunk_base_va + i as u64 + 6;
        let target = (insn_end_va as i64).wrapping_add(disp) as u64;
        if target == target_va {
            return true;
        }
    }
    false
}

/// 验证已知 RVA 是否被代码中的 getter/setter mov 指令引用（同一模块基址校验通过后缓存，避免每次 attach 重扫）。
#[cfg(target_os = "windows")]
fn verify_known_rva(handle: isize, base: u64, size: u64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static VERIFIED_TARGET: AtomicU64 = AtomicU64::new(0);
    let target_va = base + KNOWN_RVA;
    if VERIFIED_TARGET.load(Ordering::Relaxed) == target_va {
        return true;
    }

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
        if ok != 0 && got >= 6 && has_ref_to_address(&buf[..got], base + off, target_va) {
            VERIFIED_TARGET.store(target_va, Ordering::Relaxed);
            return true;
        }
        // 块间重叠 31 字节，防止跨块漏掉 RIP 指令；块不可读时也步进继续下一块
        off += (1 << 20) - 31;
    }
    false
}

/// 定位帧率变量绝对地址。先试已知偏移（需通过指令引用交叉校验），失败则按镜像范围做特征码扫描。
#[cfg(target_os = "windows")]
pub fn locate(handle: isize, base: u64) -> Option<(u64, Method)> {
    // 1) 已知偏移 + 代码指令引用交叉校验
    if let Some(v) = read_u32(handle, base + KNOWN_RVA)
        && looks_like_cap(v)
        && let Some(size) = image_size(handle, base)
        && verify_known_rva(handle, base, size)
    {
        return Some((base + KNOWN_RVA, Method::Known));
    }

    // 2) 特征码扫描（1MB 分块，块间重叠 31 字节防止跨块漏配）
    //    边界 = 模块自身的 SizeOfImage。读不到 PE 头就放弃扫描：连镜像多大都不知道，
    //    盲扫一段凑出来的长度只会读到相邻模块里去。
    let size = image_size(handle, base)?;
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
            // 遇到局部不可读页跳过该块继续扫后续段，不因单个坏块放弃整个模块
            off += (1 << 20) - 31;
            continue;
        }
        // 若首个模式候选处的值不合法（假匹配），继续向后扫同一分块，不放弃整块
        let slice = &buf[..got];
        let mut from = 0usize;
        while let Some((pos, target)) = next_match(slice, off, from) {
            if let Some(v) = read_u32(handle, base + target)
                && looks_like_cap(v)
            {
                return Some((base + target, Method::Signature));
            }
            from = pos + 1;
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
        v.extend_from_slice(&disp.wrapping_sub(16).to_le_bytes()); // setter 晚 16 字节，同一地址需 disp-16
        v.push(0xC3);
        v
    }

    #[test]
    fn size_of_image_reads_optional_header_not_section_alignment() {
        let mut dos = [0u8; 64];
        dos[0] = b'M';
        dos[1] = b'Z';
        dos[0x3C] = 0x80; // e_lfanew（仅 parse 校验 MZ，不依赖此处）
        let mut nt = vec![0u8; 0x60];
        nt[0..4].copy_from_slice(b"PE\0\0");
        // nt + 0x38 处放 SectionAlignment = 0x1000（回归陷阱：不能把它当 SizeOfImage 返回）
        nt[0x38..0x3C].copy_from_slice(&0x1000u32.to_le_bytes());
        // nt + 0x50 处放真实 SizeOfImage = 0x20B6000
        nt[0x50..0x54].copy_from_slice(&0x20B6000u32.to_le_bytes());
        assert_eq!(parse_size_of_image(&dos, &nt), Some(0x20B6000));

        // 非页对齐 / 超出合理上下界时拒绝
        nt[0x50..0x54].copy_from_slice(&0x1234u32.to_le_bytes());
        assert_eq!(parse_size_of_image(&dos, &nt), None);
        nt[0x50..0x54].copy_from_slice(&0x0u32.to_le_bytes());
        assert_eq!(parse_size_of_image(&dos, &nt), None);
        // 缺少 MZ / PE 签名拒绝
        assert_eq!(parse_size_of_image(&[0u8; 64], &nt), None);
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
    fn rip_ref_check_accepts_real_getter_and_setter() {
        // 模拟代码段基址 0x10000，在第 64 字节放 mov eax, [rip+disp] 指向目标 0x20000
        let base = 0x10000u64;
        let target = 0x20000u64;
        let mut code = vec![0x90u8; 128];
        let insn_va = base + 64;
        let disp = (target as i64 - (insn_va + 6) as i64) as i32;
        code[64..70].copy_from_slice(&[0x8B, 0x05, disp.to_le_bytes()[0], disp.to_le_bytes()[1], disp.to_le_bytes()[2], disp.to_le_bytes()[3]]);
        assert!(has_ref_to_address(&code, base, target));

        // setter mov [rip+disp], ecx（指令位置不同，按自身 RIP 重新计算 disp）
        code.fill(0x90);
        let disp2 = (target as i64 - (base + 32 + 6) as i64) as i32;
        code[32..38].copy_from_slice(&[0x89, 0x0D, disp2.to_le_bytes()[0], disp2.to_le_bytes()[1], disp2.to_le_bytes()[2], disp2.to_le_bytes()[3]]);
        assert!(has_ref_to_address(&code, base, target));

        // 不指向目标地址 / 缓冲区过短：均不命中且不 panic
        assert!(!has_ref_to_address(&code, base, target + 4));
        assert!(!has_ref_to_address(&code[..3], base, target));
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
    fn rejects_setter_pointing_to_different_address() {
        let mut pat = build_pattern(0x1234);
        pat[18..22].copy_from_slice(&(0x1234i32 - 8).to_le_bytes());
        assert!(scan_chunk(&pat, 0x1000).is_none());
    }

    #[test]
    fn negative_displacement() {
        let mut buf = vec![0x90; 64];
        buf[10..10 + 23].copy_from_slice(&build_pattern(-0x50));
        let (insn, target) = scan_chunk(&buf, 0x2000).unwrap();
        assert_eq!(target, insn + 6 - 0x50);
    }
}
