//! Kernel-backed global allocator and panic handler for the in-kernel
//! build of the core crates. The actual memory comes from the C shim
//! (`kvmalloc`/`kvfree`); panics are fatal and land in `BUG()`.

use core::alloc::{GlobalAlloc, Layout};

unsafe extern "C" {
    fn zfsrs_kalloc(size: usize, align: usize) -> *mut u8;
    fn zfsrs_kfree(ptr: *mut u8);
    fn zfsrs_panic(msg: *const u8, len: usize) -> !;
}

struct KernelAlloc;

unsafe impl GlobalAlloc for KernelAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { zfsrs_kalloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        unsafe { zfsrs_kfree(ptr) }
    }
}

#[global_allocator]
static ALLOCATOR: KernelAlloc = KernelAlloc;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    struct Buf {
        bytes: [u8; 256],
        used: usize,
    }
    impl core::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let take = s.len().min(self.bytes.len() - self.used);
            self.bytes[self.used..self.used + take]
                .copy_from_slice(&s.as_bytes()[..take]);
            self.used += take;
            Ok(())
        }
    }
    let mut buf = Buf { bytes: [0; 256], used: 0 };
    let _ = core::fmt::write(&mut buf, format_args!("{info}"));
    unsafe { zfsrs_panic(buf.bytes.as_ptr(), buf.used) }
}
