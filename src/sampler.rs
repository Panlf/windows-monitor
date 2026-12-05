//! 后台采样线程：低优先级、按配置间隔采集，负责记录 CSV 与发布最新采样值

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
};

use crate::collect::Collector;
use crate::metrics::{Metric, Sample};
use crate::recorder::Recorder;
use crate::util;

/// 采样线程命令
pub enum Cmd {
    Start {
        dir: String,
        interval: u32,
        metrics: Vec<Metric>,
    },
    Stop,
}

/// 记录状态（供界面显示；悬浮窗只显示状态点，rows 计数与错误详情不再展示，
/// 错误详情在产生时写诊断日志，避免信息丢失）
#[allow(dead_code)]
pub enum Status {
    Idle,
    Recording { rows: u64 },
    Error(String),
}

pub struct Shared {
    pub latest: Mutex<Option<Sample>>,
    pub cmds: Mutex<Vec<Cmd>>,
    pub status: Mutex<Status>,
    pub refresh_secs: AtomicU32,
    pub running: AtomicBool,
    /// 停机唤醒：让采样线程的休眠可被立即打断，退出时能走完收尾
    /// （释放 Collector → Ring0::Drop 卸载内核驱动），而不是被 OS 强杀留下驱动残留。
    wake: Mutex<()>,
    wake_cv: Condvar,
}

impl Shared {
    pub fn new(refresh_secs: u32) -> Arc<Shared> {
        Arc::new(Shared {
            latest: Mutex::new(None),
            cmds: Mutex::new(Vec::new()),
            status: Mutex::new(Status::Idle),
            refresh_secs: AtomicU32::new(refresh_secs.clamp(1, 3600)),
            running: AtomicBool::new(true),
            wake: Mutex::new(()),
            wake_cv: Condvar::new(),
        })
    }

    pub fn push_cmd(&self, cmd: Cmd) {
        util::lock_recover(&self.cmds).push(cmd);
    }

    pub fn latest(&self) -> Option<Sample> {
        util::lock_recover(&self.latest).clone()
    }

    /// 请求停机：置标志 + 唤醒休眠中的采样线程，使其立即进入收尾。
    pub fn request_stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        self.wake_cv.notify_all();
    }

    /// 可打断休眠：等到 deadline，或 running 变 false 时立即返回。
    /// 用 Mutex+Condvar 而非裸 sleep——退出时不必等满一个采样周期。
    fn sleep_or_stop(&self, secs: u32) {
        let deadline = Instant::now() + Duration::from_secs(secs as u64);
        let mut guard = util::lock_recover(&self.wake);
        while self.running.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, _) = self
                .wake_cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }
}

/// 启动采样线程
pub fn spawn(shared: Arc<Shared>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        unsafe {
            // 低于普通优先级，避免影响前台应用
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        }
        let mut collector = Collector::new();
        let mut recorder: Option<Recorder> = None;

        while shared.running.load(Ordering::Relaxed) {
            // 1. 处理控制命令
            let cmds: Vec<Cmd> = std::mem::take(&mut *util::lock_recover(&shared.cmds));
            for cmd in cmds {
                match cmd {
                    Cmd::Start {
                        dir,
                        interval,
                        metrics,
                    } => {
                        drop_recorder(&shared, recorder.take());
                        // 只取盘符建列，不做全量采样（避免重置 CPU/网络差值基线）。
                        // 底层 WMI 调用可能 panic，捕获后退化为空盘符列表，不让采样线程崩掉。
                        let disks =
                            catch_panic("disk_names", Vec::new(), || collector.disk_names());
                        let started =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                Recorder::start(&dir, interval, &metrics, &disks)
                            }));
                        match started {
                            Ok(Ok(r)) => {
                                *util::lock_recover(&shared.status) = Status::Recording { rows: 0 };
                                recorder = Some(r);
                            }
                            Ok(Err(e)) => {
                                util::debug_log(&format!("记录启动失败：{}", e));
                                *util::lock_recover(&shared.status) = Status::Error(e);
                            }
                            Err(_) => {
                                util::debug_log("记录启动发生 panic，已跳过本次录制");
                                *util::lock_recover(&shared.status) =
                                    Status::Error("记录启动异常".into());
                            }
                        }
                    }
                    Cmd::Stop => {
                        drop_recorder(&shared, recorder.take());
                        *util::lock_recover(&shared.status) = Status::Idle;
                    }
                }
            }

            // 2. 采集。捕获 panic：单次底层读取异常不阻断录制，避免整个采样线程崩溃。
            let now = util::now_unix();
            let s = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collector.sample()))
                .unwrap_or_else(|_| {
                    util::debug_log("采样发生 panic，本次使用空样本");
                    Sample::empty(now)
                });

            // 3. 记录（内部按记录间隔节流）。写 CSV 也可能因磁盘异常 panic，
            //    一并捕获，保证采样线程与界面状态机不会因为一次 IO 事故永久卡死。
            if let Some(r) = recorder.as_mut() {
                let rows = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    r.write_if_due(&s);
                    r.rows()
                }));
                match rows {
                    Ok(rows) => *util::lock_recover(&shared.status) = Status::Recording { rows },
                    Err(_) => util::debug_log("写 CSV 发生 panic，本行跳过"),
                }
            }

            // 4. 发布最新值
            *util::lock_recover(&shared.latest) = Some(s);

            // 5. 休眠。采样周期取「刷新间隔」与「记录间隔」的较小值：
            //    录制时不再无条件压到 1 秒（record_interval=60 时前 59 次采集全白做）。
            //    休眠可被停机信号打断，退出无需等满整个周期。
            let base = shared.refresh_secs.load(Ordering::Relaxed).max(1);
            let tick = match recorder.as_ref() {
                Some(r) => base.min(r.interval_secs()),
                None => base,
            };
            shared.sleep_or_stop(tick);
        }
        // 正常收尾：释放 Recorder 与 Collector，触发 Ring0::Drop 卸载内核驱动。
        drop_recorder(&shared, recorder.take());
        util::debug_log("采样线程：正常退出，已释放采集器（Ring0 驱动已卸载）");
    })
}

/// 捕获闭包 panic，失败时返回默认值并记录日志。
fn catch_panic<T>(label: &str, default: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        util::debug_log(&format!("采样：{} 发生 panic，已降级处理", label));
        default
    })
}

fn drop_recorder(shared: &Shared, r: Option<Recorder>) {
    if r.is_some() {
        *util::lock_recover(&shared.status) = Status::Idle;
    }
    drop(r);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：停机请求必须立刻唤醒休眠中的采样线程，使其能走完收尾。
    /// 若退回裸 sleep，大 refresh_secs 下退出会等满整个周期。
    #[test]
    fn stop_wakes_sleep_immediately() {
        let shared = Shared::new(3600);
        let wait = shared.clone();
        let h = std::thread::spawn(move || {
            let t = Instant::now();
            wait.sleep_or_stop(3600);
            t.elapsed()
        });
        std::thread::sleep(Duration::from_millis(50));
        shared.request_stop();
        let elapsed = h.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(2),
            "停机未及时唤醒休眠，耗时 {:?}",
            elapsed
        );
    }

    /// 毒化的锁必须能恢复，不能让连锁 panic 打崩界面。
    #[test]
    fn poisoned_lock_recovers() {
        let m = Arc::new(Mutex::new(7u32));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("毒化测试");
        })
        .join();
        assert!(m.is_poisoned());
        let g = util::lock_recover(&m);
        assert_eq!(*g, 7);
    }
}
