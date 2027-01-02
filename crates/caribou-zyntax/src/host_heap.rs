//! The core heap as Zyntax's: the table Zyntax's allocation entry points
//! delegate to once it is installed (`zyntax_compiler::host_heap`). What a
//! program allocates comes from the core heap and the core's collector
//! reclaims what drop insertion does not free; what the runtime keeps from
//! its own tables is held, rooted until the runtime frees it; Zyntax's
//! roots and threads are the core collector's; and a reference type's
//! objects carry the core's descriptor for it (`object::type_header`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{LazyLock, Mutex, Once};

use caribou::heap::{self, Handle};
use zyntax_compiler::host_heap::{HOST_HEAP_VERSION, HeapKind, HostHeap, SpanReader};

/// The held blocks, each rooted by its handle until freed.
static HELD: LazyLock<Mutex<HashMap<usize, Handle>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

unsafe extern "C" fn alloc(_cx: *mut c_void, size: usize, kind: HeapKind) -> *mut u8 {
    // Zeroed and 16-byte aligned, as the core heap gives every block.
    let Some(block) = heap::gc_alloc(size.max(1)) else {
        return std::ptr::null_mut();
    };
    let block = block.as_ptr();
    if kind == HeapKind::Held {
        HELD.lock()
            .unwrap()
            .insert(block as usize, heap::handle_new(block));
    }
    block
}

unsafe extern "C" fn free(_cx: *mut c_void, ptr: *mut u8) {
    if let Some(handle) = HELD.lock().unwrap().remove(&(ptr as usize)) {
        heap::handle_release(handle);
    }
    // Only the start of a live block: one the collector already reclaimed,
    // or an interior address, is left alone.
    if heap::containing_allocation(ptr as usize).is_some_and(|(start, _)| start == ptr as usize) {
        unsafe { heap::free_allocation(ptr) };
    }
}

unsafe extern "C" fn realloc(cx: *mut c_void, ptr: *mut u8, size: usize) -> *mut u8 {
    let kind = if HELD.lock().unwrap().contains_key(&(ptr as usize)) {
        HeapKind::Held
    } else {
        HeapKind::Collected
    };
    let old = unsafe { heap::allocation_size(ptr.cast()) };
    let block = unsafe { alloc(cx, size, kind) };
    if block.is_null() {
        return block;
    }
    // The new block is zeroed, so what it gains past the old is zero.
    unsafe { std::ptr::copy_nonoverlapping(ptr, block, old.min(size)) };
    unsafe { free(cx, ptr) };
    block
}

unsafe extern "C" fn owns(_cx: *mut c_void, ptr: *const u8) -> bool {
    heap::in_heap(ptr.cast())
}

unsafe extern "C" fn add_root_range(_cx: *mut c_void, start: *const u8, len: usize) {
    unsafe { heap::add_root_range(start, len) };
}

unsafe extern "C" fn add_root_spans(
    _cx: *mut c_void,
    start: *const u8,
    len: usize,
    reader: SpanReader,
) {
    unsafe { heap::add_root_spans(start, len, reader) };
}

unsafe extern "C" fn remove_root_range(_cx: *mut c_void, start: *const u8) {
    heap::remove_root(start);
}

unsafe extern "C" fn thread_enter(_cx: *mut c_void, stack_top: *const u8) {
    unsafe { heap::register_thread(stack_top.cast_mut().cast()) };
}

unsafe extern "C" fn thread_leave(_cx: *mut c_void) {
    heap::unregister_thread();
}

/// The heap records the stack pointer of its own frame, below `stack_low`,
/// so what the contract keeps from there up is scanned.
unsafe extern "C" fn thread_block(_cx: *mut c_void, _stack_low: *const u8) {
    heap::gc_set_blocking(true);
}

unsafe extern "C" fn thread_unblock(_cx: *mut c_void) {
    heap::gc_set_blocking(false);
}

unsafe extern "C" fn thread_safepoint(_cx: *mut c_void) {
    heap::gc_safepoint();
}

/// Make the core heap Zyntax's, once per process, before the first
/// runtime is made.
pub fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // A thread can enter and leave before the program allocates.
        heap::init();
        let table = HostHeap {
            version: HOST_HEAP_VERSION,
            size: std::mem::size_of::<HostHeap>() as u32,
            context: std::ptr::null_mut(),
            alloc,
            free,
            realloc,
            owns,
            add_root_range,
            add_root_spans,
            remove_root_range,
            thread_enter,
            thread_leave,
            type_header: Some(crate::object::type_header),
            thread_block: Some(thread_block),
            thread_unblock: Some(thread_unblock),
            thread_safepoint: Some(thread_safepoint),
        };
        // SAFETY: every slot is callable from any thread for the rest of
        // the process, and there is no context to outlive.
        if let Err(e) = unsafe { zyntax_compiler::host_heap::install(&table) } {
            eprintln!("caribou: zyntax keeps its own heap: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use zyntax_compiler::host_heap::SpanVisit;

    /// Hold an object across a wait and say what is live after it. Its frame is
    /// below the one that entered, so the scan covers it.
    #[inline(never)]
    fn hold_across_a_wait(blocked: &mpsc::Sender<usize>, woken: &mpsc::Receiver<()>) -> [bool; 2] {
        let cx = std::ptr::null_mut();
        let mut held = [0usize; 2];
        held[0] = unsafe { alloc(cx, 64, HeapKind::Collected) } as usize;
        let held = std::hint::black_box(&mut held);
        unsafe { thread_block(cx, held.as_ptr().cast()) };
        blocked.send(held.as_mut_ptr() as usize).unwrap();
        woken.recv().unwrap();
        unsafe { thread_unblock(cx) };
        let live = std::hint::black_box(held).map(|at| heap::is_allocation_start(at as *const _));
        unsafe { thread_safepoint(cx) };
        live
    }

    /// A thread in a wait does not hold a collection up, and what it holds
    /// from `stack_low` up survives each one, a pointer stored meanwhile by
    /// another thread among it.
    #[test]
    fn a_waiting_thread_is_scanned_and_not_waited_for() {
        heap::init();
        let (blocked, is_blocked) = mpsc::channel();
        let (wake, woken) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let top = 0usize;
            unsafe { thread_enter(std::ptr::null_mut(), (&raw const top).cast()) };
            let live = hold_across_a_wait(&blocked, &woken);
            unsafe { thread_leave(std::ptr::null_mut()) };
            std::hint::black_box(&top);
            live
        });
        let held = is_blocked.recv().unwrap() as *mut usize;
        for turn in 0..3 {
            if turn == 1 {
                let stored = unsafe { alloc(std::ptr::null_mut(), 64, HeapKind::Collected) };
                unsafe { held.add(1).write_volatile(stored as usize) };
            }
            let began = Instant::now();
            heap::major();
            assert!(
                began.elapsed() < Duration::from_secs(1),
                "waited for the thread"
            );
        }
        wake.send(()).unwrap();
        assert_eq!(waiter.join().unwrap(), [true, true]);
    }

    /// Zyntax keeps one root for an address: registering it again replaces
    /// it, whichever kind either is, and one removal ends it.
    #[test]
    fn an_address_holds_one_root() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn reader(_: *const u8, _: usize, _: SpanVisit, _: *mut c_void) {
            READS.fetch_add(1, Ordering::Relaxed);
        }
        heap::init();
        let reads = || {
            let before = READS.load(Ordering::Relaxed);
            heap::major();
            READS.load(Ordering::Relaxed) - before
        };
        let cx = std::ptr::null_mut();
        let memory = Box::new([0usize; 4]);
        let start = memory.as_ptr().cast::<u8>();
        unsafe {
            // A range that grew in place, then a span root at its address.
            add_root_range(cx, start, 8);
            add_root_range(cx, start, 16);
            remove_root_range(cx, start);
            add_root_spans(cx, start, 8, reader);
            assert_ne!(reads(), 0);
            remove_root_range(cx, start);
            assert_eq!(reads(), 0, "read after its removal");

            add_root_spans(cx, start, 8, reader);
            add_root_spans(cx, start, 8, reader);
            remove_root_range(cx, start);
            assert_eq!(reads(), 0, "registered twice, removed once");

            add_root_spans(cx, start, 8, reader);
            add_root_range(cx, start, 8);
            assert_eq!(reads(), 0, "replaced by a range");
            remove_root_range(cx, start);
        }
    }
}
