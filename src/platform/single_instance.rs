//! 单实例互斥锁与已有实例唤醒：防止重复打开导致后台残留多开。

#[cfg(target_os = "windows")]
mod imp {
    use std::cell::Cell;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, FindWindowW, SetForegroundWindow, ShowWindow, ASFW_ANY,
        SW_RESTORE,
    };

    const MUTEX_NAME: &str = "Local\\PetitPlanetFPSPlus.SingleInstance";
    const WAKE_EVENT_NAME: &str = "Local\\PetitPlanetFPSPlus.ActivateEvent";
    const WINDOW_TITLE: &str = "PetitPlanet FPS+";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct SingleInstanceGuard {
        mutex: Cell<isize>,
        wake_event: Cell<isize>,
    }

    impl SingleInstanceGuard {
        /// 尝试获取单实例锁。若已有实例在运行，则唤醒已有实例并返回 `None`。
        pub fn acquire() -> Option<Self> {
            let mutex_name = to_wide(MUTEX_NAME);
            let event_name = to_wide(WAKE_EVENT_NAME);

            let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
            if mutex.is_null() {
                // 系统对象创建异常时放行，避免意外阻塞启动
                let ev = unsafe { CreateEventW(null(), 0, 0, event_name.as_ptr()) };
                return Some(Self {
                    mutex: Cell::new(0),
                    wake_event: Cell::new(ev as isize),
                });
            }

            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                notify_existing(&event_name);
                unsafe { CloseHandle(mutex) };
                return None;
            }

            let ev = unsafe { CreateEventW(null(), 0, 0, event_name.as_ptr()) };
            Some(Self {
                mutex: Cell::new(mutex as isize),
                wake_event: Cell::new(ev as isize),
            })
        }

        /// 非阻塞检查并消费一次唤醒信号（供主线程轮询调用）。
        pub fn take_activation(&self) -> bool {
            let ev = self.wake_event.get();
            if ev == 0 {
                return false;
            }
            unsafe { WaitForSingleObject(ev as _, 0) == WAIT_OBJECT_0 }
        }

        /// 提前释放单实例互斥锁与唤醒事件（供在线更新重启拉起新进程前调用，避免新进程误判重复启动）。
        pub fn release(&self) {
            unsafe {
                let ev = self.wake_event.replace(0);
                if ev != 0 {
                    CloseHandle(ev as _);
                }
                let m = self.mutex.replace(0);
                if m != 0 {
                    CloseHandle(m as _);
                }
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.release();
        }
    }

    fn notify_existing(event_name: &[u16]) {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr());
            if !ev.is_null() {
                let _ = SetEvent(ev);
                CloseHandle(ev);
                return;
            }

            let title = to_wide(WINDOW_TITLE);
            let hwnd = FindWindowW(null(), title.as_ptr());
            if !hwnd.is_null() {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    pub struct SingleInstanceGuard;

    impl SingleInstanceGuard {
        pub fn acquire() -> Option<Self> {
            Some(Self)
        }

        pub fn take_activation(&self) -> bool {
            false
        }

        pub fn release(&self) {}
    }
}

pub use imp::SingleInstanceGuard;
