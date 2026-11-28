// Copyright 2018-2020 Matthieu Felix
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

/// General strategy
///
/// We maintain a set of pools, each of which contains some number (256 currently) of entries.
/// Each entry is either empty, or contains a value. Empty entries are part of a linked list.
///
/// A Heap object manages pools. When we need to perform an allocation, we take the first pool
/// we find with at least one free entry, and make that entry occupied. We edit the free entry
/// linked list accordingly.
///
/// Each pool also has a bitvec for the mark phase of GC.
///
/// RootPtrs are special pointers that implement Drop. When they are dropped, they automatically
/// unroot themselves from the heap. PoolPtrs are regular pointers that do not require roots to
/// exist.
///
/// This means that access through a PoolPtr might cause a segfault if the root has actually already
/// been dropped.
use std::cell::{Cell, UnsafeCell};
use std::convert::{From, TryFrom};
use std::fmt::{self, Debug, Error, Formatter};
use std::ops::Deref;
use std::rc::{Rc, Weak};
use std::str::FromStr;

use log::{debug, trace};

use crate::value::Value;
use crate::vm::Vm;

const POOL_ENTRIES: u16 = 1 << 8;
const FIRST_GC: usize = 1024 * 1024;
const MAX_OBJECTS: usize = 50 * 1024 * 1024;
const GC_GROWTH: f32 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcMode {
    Off,
    DebugHeavy,
    DebugNormal,
    Normal,
}

impl GcMode {
    fn is_debug(self) -> bool {
        self == GcMode::DebugHeavy || self == GcMode::DebugNormal
    }

    fn is_normal(self) -> bool {
        self == GcMode::DebugNormal || self == GcMode::Normal
    }
}

impl FromStr for GcMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "off" => Ok(GcMode::Off),
            "normal" => Ok(GcMode::Normal),
            "debug" => Ok(GcMode::DebugNormal),
            "debug-heavy" => Ok(GcMode::DebugHeavy),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FreePoolEntry {
    prev: Option<u16>,
    next: Option<u16>,
}

struct UsedPoolEntry(Value);

impl Debug for UsedPoolEntry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

#[derive(Debug)]
enum PoolEntry {
    Free(FreePoolEntry),
    Used(UsedPoolEntry),
}

impl PoolEntry {
    fn is_free(&self) -> bool {
        match self {
            PoolEntry::Free(_) => true,
            PoolEntry::Used(_) => false,
        }
    }
}

impl Default for PoolEntry {
    fn default() -> Self {
        PoolEntry::Free(FreePoolEntry {
            prev: None,
            next: None,
        })
    }
}

struct Pool {
    data: [UnsafeCell<PoolEntry>; POOL_ENTRIES as usize],
    free_block: Cell<Option<u16>>,
    allocated: Cell<u16>,
    marked: [Cell<bool>; POOL_ENTRIES as usize],
    generations: [Cell<u64>; POOL_ENTRIES as usize],
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        let mut data_string = "[".to_string();
        data_string.push_str(
            &self.data[..]
                .iter()
                .map(|pe| format!("{:?}", unsafe { &*pe.get() }))
                .collect::<Vec<_>>()
                .join(", "),
        );
        data_string.push(']');
        f.debug_struct("Pool")
            .field("data", &data_string)
            .field("free", &self.free_block.get())
            .field("allocated", &self.allocated.get())
            .finish()
    }
}

impl Pool {
    fn new() -> Rc<Self> {
        let data = std::array::from_fn(|i_block| {
            let i_block = u16::try_from(i_block).expect("pool index fits in u16");
            UnsafeCell::new(PoolEntry::Free(FreePoolEntry {
                prev: if i_block == 0 {
                    None
                } else {
                    Some(i_block - 1)
                },
                next: if i_block == POOL_ENTRIES - 1 {
                    None
                } else {
                    Some(i_block + 1)
                },
            }))
        });
        let pool = Pool {
            data,
            free_block: Cell::new(Some(0)),
            allocated: Cell::new(0),
            marked: std::array::from_fn(|_| Cell::new(false)),
            generations: std::array::from_fn(|_| Cell::new(0)),
        };
        Rc::new(pool)
    }
}

impl Pool {
    fn allocate(&self, value: Value) -> Option<PoolPtr> {
        if let Some(old_free_index) = self.free_block.get() {
            trace!("ALLC(pool) {:?} at {}", &value, old_free_index);
            let entry = unsafe { &mut *self.data[usize::from(old_free_index)].get() };
            let next = if let PoolEntry::Free(e) = entry {
                e.next
            } else {
                panic!("free not pointing to free entry")
            };
            *entry = PoolEntry::Used(UsedPoolEntry(value));
            if let Some(next) = next {
                if let PoolEntry::Free(e) = unsafe { &mut *self.data[usize::from(next)].get() } {
                    e.prev = None
                } else {
                    panic!("free->next not pointing to free entry")
                }
            }
            self.free_block.set(next);
            self.allocated.set(self.allocated.get() + 1);
            let generation = self.generations[usize::from(old_free_index)]
                .get()
                .checked_add(1)
                .expect("pool slot generation overflow");
            self.generations[usize::from(old_free_index)].set(generation);
            Some(PoolPtr {
                pool: self as *const Pool,
                idx: old_free_index,
                generation,
            })
        } else {
            debug_assert_eq!(self.allocated.get(), POOL_ENTRIES);
            None
        }
    }

    #[cfg(test)]
    fn free(&self, idx: u16, debug: bool) {
        self.free_ref(idx, debug);
    }

    /// Frees the memory at the specified address by returning the memory to the free list.
    ///
    /// If the GC is in debug mode, the memory will be marked free, but not returned to the free
    /// list. This allows us to get a nice error, instead of a segmentation fault or garbage data,
    /// when freed memory is accessed again.
    fn free_ref(&self, idx: u16, debug: bool) {
        let entry = unsafe { &mut *self.data[usize::from(idx)].get() };
        debug_assert!(!entry.is_free(), "freeing free entry!");
        // println!("freeing {:?} at {:?} {}", self.data[usize::from(idx)], self as *const Self, idx);
        *entry = PoolEntry::Free(FreePoolEntry {
            prev: None,
            next: if debug { None } else { self.free_block.get() },
        });

        if let Some(free_index) = self.free_block.get() {
            if let PoolEntry::Free(f) = unsafe { &mut *self.data[usize::from(free_index)].get() } {
                debug_assert_eq!(f.prev, None);
                if !debug {
                    f.prev = Some(idx);
                }
            } else {
                panic!("free_block not pointing at free entry");
            }
        }
        if !debug {
            self.free_block.set(Some(idx));
            self.allocated.set(self.allocated.get() - 1);
        }
    }

    /// Returns the number of freed entries
    fn sweep(&self, debug: bool) -> u16 {
        let init = self.allocated.get();
        for i_mark in 0..self.marked.len() {
            let mark = self.marked[i_mark].get();
            if !mark && !unsafe { &*self.data[i_mark].get() }.is_free() {
                trace!("FREE {:?} / {}", self as *const Pool, i_mark);
                self.free_ref(u16::try_from(i_mark).unwrap(), debug)
            }
        }
        for mark in &self.marked {
            mark.set(false);
        }
        init - self.allocated.get()
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Copy)]
pub struct PoolPtr {
    pool: *const Pool,
    idx: u16,
    generation: u64,
}

impl Deref for PoolPtr {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        let pool = unsafe { &*self.pool };
        assert_eq!(
            pool.generations[usize::from(self.idx)].get(),
            self.generation,
            "stale pool pointer"
        );
        match unsafe { &*pool.data[usize::from(self.idx)].get() } {
            PoolEntry::Used(u) => &u.0,
            PoolEntry::Free(_) => panic!("dereferencing freed value at {:?}", self),
        }
    }
}

impl PoolPtr {
    /// Extends a value reference beyond the borrow of this handle.
    ///
    /// The caller must ensure that the pool and this slot stay alive for the
    /// entire returned lifetime. This legacy API should be replaced with
    /// access through a rooted handle or a scoped GC guard.
    pub fn long_lived<'b>(&self) -> &'b Value {
        unsafe { std::mem::transmute::<&Value, _>(self) }
    }
}

#[cfg(any(debug_assertions, test))]
impl PoolPtr {
    fn maybe_deref(&self) -> &PoolEntry {
        let pool = unsafe { &*self.pool };
        assert_eq!(
            pool.generations[usize::from(self.idx)].get(),
            self.generation,
            "stale pool pointer"
        );
        unsafe { &*pool.data[usize::from(self.idx)].get() }
    }

    pub fn ok(&self) -> bool {
        self.idx < POOL_ENTRIES
    }
}

pub struct MarkStack(Vec<PoolPtr>);

impl MarkStack {
    pub fn push(&mut self, v: PoolPtr) {
        #[cfg(debug_assertions)]
        {
            debug_assert!(v.ok());
        }
        self.0.push(v);
    }

    fn get_vec(&mut self) -> &mut Vec<PoolPtr> {
        &mut self.0
    }
}

pub trait Trace {
    fn trace(&self, v: &mut MarkStack);
}

#[derive(Debug)]
struct Heap {
    pools: Vec<Rc<Pool>>,
    full_pools: Vec<Rc<Pool>>,
    roots: Vec<Option<PoolPtr>>,
    free_roots: Vec<usize>,
    allocated_values: usize,
    next_gc: usize,
    gc_mode: GcMode,
    // Snapshots of VM roots. GC runs only between instructions, after the
    // current VM has refreshed its snapshot.
    vms: Vec<Vec<PoolPtr>>,
    instruction_depth: usize,
    pending_gc: bool,
}

impl Default for Heap {
    fn default() -> Self {
        Heap {
            pools: Vec::new(),
            full_pools: Vec::new(),
            roots: Vec::new(),
            free_roots: Vec::new(),
            allocated_values: 0,
            next_gc: FIRST_GC,
            gc_mode: GcMode::Off,
            vms: Vec::new(),
            instruction_depth: 0,
            pending_gc: false,
        }
    }
}

impl Heap {
    fn allocate(&mut self, v: Value) -> PoolPtr {
        if self.instruction_depth == 0 {
            self.maybe_gc();
        } else if self.gc_mode == GcMode::DebugHeavy
            || (self.gc_mode.is_normal() && self.allocated_values > self.next_gc)
        {
            self.pending_gc = true;
        }

        if self.pools.is_empty() {
            self.pools.push(Pool::new())
        }

        let last_pool = self.pools.last().expect("no free pools");
        let ptr = last_pool.allocate(v).expect("full pool in non-full list");
        if last_pool.allocated.get() == POOL_ENTRIES {
            let pool = self.pools.pop().unwrap();
            self.full_pools.push(pool);
        }
        self.allocated_values += 1;
        trace!("ALLC(heap) {:?} for {:?}", ptr, *ptr);
        ptr
    }

    fn maybe_gc(&mut self) {
        if self.gc_mode == GcMode::DebugHeavy {
            debug!("running GC");
            self.gc();
            debug!("done with GC");
        } else if self.gc_mode.is_normal() && self.allocated_values > self.next_gc {
            debug!("running GC: allocated {}", self.allocated_values);
            self.gc();
            self.next_gc = num_traits::clamp(
                (self.allocated_values as f32 * GC_GROWTH) as usize,
                self.next_gc,
                MAX_OBJECTS,
            );
            debug!(
                "done with GC: allocated {}, next {}",
                self.allocated_values, self.next_gc
            );
        }
        self.pending_gc = false;
    }

    fn root(&mut self, p: PoolPtr) -> usize {
        #[cfg(debug_assertions)]
        {
            debug_assert!(!p.maybe_deref().is_free(), "rooting freed pointer {:?}", p,);
        }
        let index = if let Some(index) = self.free_roots.pop() {
            self.roots[index] = Some(p);
            index
        } else {
            self.roots.push(Some(p));
            self.roots.len() - 1
        };
        trace!("ROOT {:?} at {}", p, index);
        index
    }

    fn unroot(&mut self, index: usize) {
        assert!(self.roots[index].take().is_some(), "root already released");
        self.free_roots.push(index);
    }

    fn root_vm(&mut self, vm: &Vm) {
        let mut roots = MarkStack(Vec::new());
        vm.trace(&mut roots);
        self.vms.push(roots.0);
    }

    fn unroot_vm(&mut self) {
        self.vms.pop();
    }

    fn begin_vm_instruction(&mut self) {
        self.instruction_depth += 1;
    }

    fn end_vm_instruction(&mut self, vm: &Vm) {
        let roots = self.vms.last_mut().expect("VM not registered");
        roots.clear();
        let mut stack = MarkStack(std::mem::take(roots));
        vm.trace(&mut stack);
        *roots = stack.0;
        self.instruction_depth -= 1;
    }

    fn collect_pending_gc(&mut self) {
        if self.instruction_depth == 0 && self.pending_gc {
            self.maybe_gc();
        }
    }

    fn gc(&mut self) {
        let stack: Vec<_> = self.roots.iter().filter_map(|s| *s).collect();
        let mut stack = MarkStack(stack);

        for roots in &self.vms {
            stack.0.extend_from_slice(roots);
        }

        while let Some(root) = stack.get_vec().pop() {
            let pool = unsafe { &*root.pool };
            if !pool.marked[usize::from(root.idx)].get() {
                // println!("Inventorying {}", *root);
                pool.marked[usize::from(root.idx)].set(true);
                (*root).trace(&mut stack);
            }
        }
        for pool in self.pools.iter() {
            self.allocated_values -= usize::from(pool.sweep(self.gc_mode.is_debug()));
        }
        for pool in self.full_pools.iter() {
            self.allocated_values -= usize::from(pool.sweep(self.gc_mode.is_debug()));
        }
        for i_pool in (0..self.full_pools.len()).rev() {
            if self.full_pools[i_pool].allocated.get() != POOL_ENTRIES {
                let pool = self.full_pools.swap_remove(i_pool);
                self.pools.push(pool);
            }
        }
        self.pools.sort_by_key(|p| p.allocated.get())
    }
}

pub struct RHeap(Rc<UnsafeCell<Heap>>);

impl Default for RHeap {
    fn default() -> Self {
        RHeap(Rc::new(UnsafeCell::new(Heap::default())))
    }
}

impl RHeap {
    pub fn with_gc_mode(gc_mode: GcMode) -> RHeap {
        RHeap(Rc::new(UnsafeCell::new(Heap {
            pools: vec![],
            full_pools: vec![],
            roots: vec![],
            free_roots: vec![],
            allocated_values: 0,
            next_gc: FIRST_GC,
            gc_mode,
            vms: vec![],
            instruction_depth: 0,
            pending_gc: false,
        })))
    }

    pub fn allocate(&self, v: Value) -> PoolPtr {
        unsafe { &mut *self.0.get() }.allocate(v)
    }

    pub fn root(&self, v: PoolPtr) -> RootPtr {
        let s = unsafe { &mut *self.0.get() };
        let idx = s.root(v);
        let heap = Rc::downgrade(&self.0);
        RootPtr { ptr: v, heap, idx }
    }

    pub fn root_vm(&self, vm: &Vm) {
        unsafe { &mut *self.0.get() }.root_vm(vm);
    }

    pub fn unroot_vm(&self) {
        unsafe { &mut *self.0.get() }.unroot_vm();
    }

    pub fn begin_vm_instruction(&self) {
        unsafe { &mut *self.0.get() }.begin_vm_instruction();
    }

    pub fn end_vm_instruction(&self, vm: &Vm) {
        unsafe { &mut *self.0.get() }.end_vm_instruction(vm);
    }

    pub fn collect_pending_gc(&self) {
        unsafe { &mut *self.0.get() }.collect_pending_gc();
    }

    pub fn allocate_rooted(&self, v: Value) -> RootPtr {
        let ptr = self.allocate(v);
        self.root(ptr)
    }

    #[cfg(test)]
    fn gc(&self) {
        unsafe { &mut *self.0.get() }.gc()
    }
}

/// A rooted pointer. Will unroot itself when dropped.
#[derive(Debug)]
pub struct RootPtr {
    pub ptr: PoolPtr,
    heap: Weak<UnsafeCell<Heap>>,
    idx: usize,
}

impl Clone for RootPtr {
    fn clone(&self) -> Self {
        let rheap = RHeap(self.heap.upgrade().expect("heap destroyed"));
        rheap.root(self.ptr)
    }
}

impl Deref for RootPtr {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.ptr
    }
}

impl Drop for RootPtr {
    fn drop(&mut self) {
        // TODO - another option is do just ignore dead heaps as there's no need to unroot.
        //        however, a destroyed heap can mean that we have other dangling pointers.
        unsafe { &mut *self.heap.upgrade().expect("heap destroyed").get() }.unroot(self.idx);
        trace!(
            "UNRT {{ pool: {:p}, idx: {} }}",
            self.heap.upgrade().unwrap(),
            self.idx
        );
    }
}

impl RootPtr {
    pub fn pp(&self) -> PoolPtr {
        self.ptr
    }
}

#[cfg(test)]
mod test {
    use std::cell::RefCell;

    use crate::heap::{POOL_ENTRIES, Pool, RHeap};
    use crate::value::Value;

    #[test]
    fn test_alloc_free() {
        let reference = Value::String(RefCell::new("abcdef".to_string()));
        let pool = Pool::new();
        let ptr = pool.allocate(reference.clone()).expect("should have room");
        assert_eq!(pool.allocated.get(), 1);
        assert_eq!(*ptr, reference);
        pool.free(ptr.idx, false);
        assert_eq!(pool.allocated.get(), 0);
    }

    #[test]
    fn test_alloc_dealloc_alloc() {
        let pool = Pool::new();
        pool.allocate(Value::Integer(0.into()))
            .expect("should have room");
        let ptr1 = pool
            .allocate(Value::Integer(1.into()))
            .expect("should have room");
        pool.allocate(Value::Integer(2.into()))
            .expect("should have room");
        assert_eq!(pool.allocated.get(), 3);
        assert_eq!(*ptr1, Value::Integer(1.into()));
        pool.free(ptr1.idx, false);
        assert_eq!(pool.allocated.get(), 2);
        let ptr1b = pool
            .allocate(Value::Integer(3.into()))
            .expect("should have room");
        assert_eq!(ptr1b.idx, 1);
    }

    #[test]
    fn test_exhaust() {
        let val = Value::Integer(0.into());
        let pool = Pool::new();
        for _ in 0..POOL_ENTRIES {
            pool.allocate(val.clone()).expect("should have room");
        }
        assert_eq!(pool.allocate(val.clone()), None);
        pool.free(POOL_ENTRIES / 2, false);
        assert!(pool.allocate(val).is_some());
    }

    #[test]
    fn test_alloc_heap() {
        let val = Value::Integer(0.into());
        let heap = RHeap::default();
        let val_ptr = heap.allocate(val.clone());
        assert_eq!(*val_ptr, val);
    }

    #[test]
    fn test_reclaim_unrooted() {
        let val = Value::Integer(0.into());
        let heap = RHeap::default();
        let val_ptr = heap.allocate(val.clone());
        assert_eq!(*val_ptr, val);
        heap.gc();
        assert!(val_ptr.maybe_deref().is_free());
    }

    #[test]
    fn test_dont_reclaim_rooted() {
        let val = Value::Integer(0.into());
        let heap = RHeap::default();
        let val_ptr = heap.allocate(val.clone());
        let rooted_ptr = heap.root(val_ptr);
        assert_eq!(*rooted_ptr, val);
        assert_eq!(*val_ptr, val);
        heap.gc();
        assert_eq!(*rooted_ptr, val);
        assert_eq!(*val_ptr, val);
        std::mem::drop(rooted_ptr);
        heap.gc();
        assert!(val_ptr.maybe_deref().is_free());
    }

    #[test]
    fn test_handle_survives_pool_reclassification() {
        let heap = RHeap::default();
        let first = heap.allocate_rooted(Value::Integer(42.into()));
        for _ in 1..POOL_ENTRIES {
            heap.allocate(Value::Integer(0.into()));
        }
        assert_eq!(*first, Value::Integer(42.into()));
        heap.gc();
        assert_eq!(*first, Value::Integer(42.into()));
        heap.allocate(Value::Integer(7.into()));
        assert_eq!(*first, Value::Integer(42.into()));
    }

    #[test]
    #[should_panic(expected = "stale pool pointer")]
    fn test_stale_handle_cannot_read_reused_slot() {
        let pool = Pool::new();
        let old = pool.allocate(Value::Integer(1.into())).unwrap();
        pool.free(old.idx, false);
        pool.allocate(Value::Integer(2.into())).unwrap();
        let _ = *old;
    }
}
