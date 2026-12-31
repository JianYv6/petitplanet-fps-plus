//! 轻量常驻像素工作池：进程内固定最多 3 个后台 worker + 调用线程参与计算最后一份。
//!
//! 替代原先每次贴图渲染 `std::thread::scope` 临时创建 4 个 OS 线程的做法：
//! - 后台线程在首次用到池子时一次性创建并终身复用，闲时阻塞在 channel 上（0 CPU、不唤醒）；
//! - 每个 worker 栈上限设为 512KB，不驻留任何像素大缓冲，不增加最小化/托盘时的后台负载；
//! - 纯安全 Rust 实现（零 `unsafe`）：任务闭包捕获 `Arc` 或 `Copy` 参数，结果按行区间发回调用线程拼回；
//! - 容错兜底：若 worker 任务未回传（发送端提前关闭），调用线程自动补算缺失区间，绝不死锁丢数据。

use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Worker {
    tx: mpsc::Sender<Job>,
    _handle: JoinHandle<()>,
}

struct ParPool {
    workers: Vec<Worker>,
}

impl ParPool {
    fn new(max_workers: usize) -> Self {
        let mut workers = Vec::with_capacity(max_workers);
        for idx in 0..max_workers {
            let (tx, rx) = mpsc::channel::<Job>();
            let handle = thread::Builder::new()
                .name(format!("ppfps-tile-{idx}"))
                .stack_size(512 * 1024)
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        job();
                    }
                });
            match handle {
                Ok(h) => workers.push(Worker { tx, _handle: h }),
                Err(_) => break, // 系统线程数紧张时少开 worker，后续退化为少路并行或单线程
            }
        }
        Self { workers }
    }

    fn submit(&self, idx: usize, job: Job) -> Result<(), Job> {
        let Some(w) = self.workers.get(idx) else {
            return Err(job);
        };
        match w.tx.send(job) {
            Ok(()) => Ok(()),
            Err(mpsc::SendError(returned)) => Err(returned),
        }
    }
}

fn global_pool() -> &'static ParPool {
    static POOL: OnceLock<ParPool> = OnceLock::new();
    POOL.get_or_init(|| ParPool::new(3))
}

/// 将 `total_rows × row_bytes` 字节的输出缓冲按行均分为 `worker 数 + 1` 份并行计算。
/// 后台 worker 各算一段放进独立 `Vec` 回传，调用线程算最后一段并直接写入 `out` 末尾，随后拼回其余段。
/// 闭包 `compute(js, je, dst)` 负责把行区间 `[js, je)` 写入 `dst`（长度恰为 `(je - js) * row_bytes`）。
pub fn parallel_bands<F>(total_rows: usize, row_bytes: usize, out: &mut [u8], compute: F)
where
    F: Fn(usize, usize, &mut [u8]) + Send + Sync + 'static,
{
    debug_assert_eq!(out.len(), total_rows.saturating_mul(row_bytes));
    if total_rows == 0 || row_bytes == 0 {
        return;
    }

    let pool = global_pool();
    let n_parts = (pool.workers.len() + 1).min(total_rows).max(1);
    if n_parts == 1 {
        compute(0, total_rows, out);
        return;
    }

    let rows_per_part = total_rows.div_ceil(n_parts);
    let compute = Arc::new(compute);
    let (res_tx, res_rx) = mpsc::channel::<(usize, usize, Vec<u8>)>();
    let mut pending: Vec<(usize, usize, usize)> = Vec::with_capacity(n_parts - 1);

    for p in 0..n_parts - 1 {
        let js = p * rows_per_part;
        let je = (js + rows_per_part).min(total_rows);
        if js >= je {
            continue;
        }
        let c = Arc::clone(&compute);
        let tx = res_tx.clone();
        let job: Job = Box::new(move || {
            let mut local = vec![0u8; (je - js) * row_bytes];
            c(js, je, &mut local);
            let _ = tx.send((p, js, local));
        });
        // 投递失败时在当前线程立即执行该闭包（它同样会把结果发回 res_tx），保持后续回收路径一致
        if let Err(fallback) = pool.submit(p % pool.workers.len(), job) {
            fallback();
        }
        pending.push((p, js, je));
    }
    drop(res_tx); // 主线程不保留发送端：worker 完成或异常退出后 channel 会自然关闭

    // 调用线程计算最后一段，直接写目标缓冲避免一次大内存拷贝
    let last_js = (n_parts - 1) * rows_per_part;
    if last_js < total_rows {
        compute(last_js, total_rows, &mut out[last_js * row_bytes..]);
    }

    let mut done = vec![false; n_parts];
    for _ in 0..pending.len() {
        match res_rx.recv() {
            Ok((_p, js, local)) => {
                let rows = local.len() / row_bytes;
                let je = js + rows;
                if rows > 0 && je <= total_rows {
                    out[js * row_bytes..je * row_bytes].copy_from_slice(&local);
                    done[js / rows_per_part] = true;
                }
            }
            Err(_) => break, // 所有发送端均已释放（worker 退出或任务提前 drop），转入补漏
        }
    }

    // 兜底：任何未回传完成的行区间由当前线程直接补齐
    for (p, js, je) in pending {
        if !done[p] {
            compute(js, je, &mut out[js * row_bytes..je * row_bytes]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parallel_bands;

    #[test]
    fn parallel_bands_matches_single_thread_for_various_shapes() {
        for (rows, row_bytes) in [(560usize, 900usize * 4), (1, 64), (3, 128), (7, 33), (101, 4096)] {
            let mut expected = vec![0u8; rows * row_bytes];
            for (j, chunk) in expected.chunks_exact_mut(row_bytes).enumerate() {
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b = ((j * 131 + i * 17 + 7) % 251) as u8;
                }
            }
            let mut actual = vec![0u8; rows * row_bytes];
            parallel_bands(rows, row_bytes, &mut actual, move |js, _je, dst| {
                for (lj, chunk) in dst.chunks_exact_mut(row_bytes).enumerate() {
                    let j = js + lj;
                    for (i, b) in chunk.iter_mut().enumerate() {
                        *b = ((j * 131 + i * 17 + 7) % 251) as u8;
                    }
                }
            });
            assert_eq!(actual, expected, "parallel output mismatch for rows={rows}");
        }
    }

    #[test]
    fn parallel_bands_fills_every_byte_no_gaps() {
        let mut out = vec![0u8; 333 * 256];
        parallel_bands(333, 256, &mut out, |js, _je, dst| {
            for (k, b) in dst.iter_mut().enumerate() {
                *b = ((js * 997 + k) % 255 + 1) as u8; // 非零标记，验证无未写空洞
            }
        });
        assert!(out.iter().all(|&b| b != 0));
    }
}
