//! 7-Zip loads this from its folder "Formats" and talks to it as in its IArchive.h: COM objects, made by hand here.
#![cfg(windows)]
#![allow(clippy::missing_safety_doc)]
use midz::{stream, Index};
use std::ffi::c_void;
use std::io::{self, Read};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

type Hr = i32;
const OK: Hr = 0;
const FALSE: Hr = 1; // from Open: not such an archive
const NOINTERFACE: Hr = 0x80004002u32 as i32;
const FAIL: Hr = 0x80004005u32 as i32;
const NOCLASS: Hr = 0x80040111u32 as i32;
const INVALIDARG: Hr = 0x80070057u32 as i32;
const DATA_ERROR: i32 = 2; // NOperationResult

type Guid = [u8; 16];
const UNKNOWN: Guid = [0, 0, 0, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46];
const IN_ARCHIVE: Guid = [0x69, 0x0F, 0x17, 0x23, 0xC1, 0x40, 0x8A, 0x27, 0, 0, 0, 6, 0, 0x60, 0, 0];
const CLASS: Guid = [0x69, 0x0F, 0x17, 0x23, 0xC1, 0x40, 0x8A, 0x27, 0x10, 0, 0, 1, 0x10, 0x6D, 0, 0]; // 6D = midz: 7-Zip has no such number

#[link(name = "oleaut32")]
extern "system" {
    fn SysAllocStringLen(s: *const u16, n: u32) -> *mut u16;
    fn SysAllocStringByteLen(s: *const u8, n: u32) -> *mut u16;
}
/// A PROPVARIANT; 7-Zip hands over empty ones.
#[repr(C)]
pub struct Prop { vt: u16, _pad: [u16; 3], val: u64, _more: u64 }
impl Prop {
    fn str(&mut self, s: &str) {
        let s: Vec<u16> = s.encode_utf16().collect();
        (self.vt, self.val) = (8, unsafe { SysAllocStringLen(s.as_ptr(), s.len() as u32) } as u64);
    }
    fn bytes(&mut self, b: &[u8]) { (self.vt, self.val) = (8, unsafe { SysAllocStringByteLen(b.as_ptr(), b.len() as u32) } as u64) }
    fn u32(&mut self, n: u32) { (self.vt, self.val) = (19, n as u64) }
    fn u64(&mut self, n: u64) { (self.vt, self.val) = (21, n) }
}

/// Method number `$n` of a COM object of 7-Zip's.
macro_rules! call {
    ($o:expr, $n:expr, ($($t:ty),*) $(, $a:expr)*) => {{
        let o: *mut c_void = $o;
        let f = *(*(o as *const *const *const c_void)).add($n);
        std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut c_void $(, $t)*) -> Hr>(f)(o $(, $a)*)
    }};
}
unsafe fn add_ref(o: *mut c_void) { call!(o, 1, ()); }
unsafe fn release(o: *mut c_void) { call!(o, 2, ()); }

/// An IInStream.
struct In(*mut c_void);
unsafe impl Send for In {} // (midz reads from one thread at a time)
impl In {
    fn seek(&self, to: u64) -> Hr { unsafe { call!(self.0, 4, (i64, u32, *mut u64), to as i64, 0, null_mut()) } }
}
impl Read for In {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        let hr = unsafe { call!(self.0, 3, (*mut u8, u32, *mut u32), b.as_mut_ptr(), b.len().min(1 << 30) as u32, &mut n) };
        if hr == OK { Ok(n as usize) } else { Err(io::Error::other(format!("7-Zip's stream: {hr:x}"))) }
    }
}
impl Drop for In {
    fn drop(&mut self) { unsafe { release(self.0) } }
}

struct Open { ix: Index, src: In, blocks: u64 } // `blocks` = where they begin
impl Open {
    fn size(&self, file: usize) -> u64 { self.ix.files[file].1.iter().map(|&u| self.ix.units[u as usize].len as u64).sum() }
    fn packed(&self) -> u64 { self.ix.blocks.iter().map(|b| b.1 as u64).sum() }
    fn method(&self) -> &str { if self.ix.fast { "midz" } else { "midz max" } }
}

/// The files being written, through an IArchiveExtractCallback: one is open at a time.
struct Out { cb: *mut c_void, test: bool, file: *mut c_void, skip: bool, done: u64 }
type Step = Result<(), Hr>;
fn check(hr: Hr) -> Step { if hr == OK { Ok(()) } else { Err(hr) } }
impl Out {
    fn open(&mut self, i: u32) -> Step { unsafe {
        let mode = self.test as i32;
        check(call!(self.cb, 5, (u32, *mut *mut c_void, i32), i, &mut self.file, mode))?;
        self.skip = self.file.is_null() && !self.test;
        if self.skip { Ok(()) } else { check(call!(self.cb, 6, (i32), mode)) }
    } }
    fn write(&mut self, b: &[u8]) -> Step { unsafe {
        for mut b in b.chunks(4 << 20) {
            self.done += b.len() as u64;
            while !b.is_empty() && !self.file.is_null() {
                let mut n = 0u32;
                check(call!(self.file, 3, (*const u8, u32, *mut u32), b.as_ptr(), b.len() as u32, &mut n))?;
                if n == 0 { return Err(FAIL) }
                b = &b[n as usize..];
            }
            check(call!(self.cb, 4, (*const u64), &self.done))?; // (this is where "Cancel" arrives)
        }
        Ok(())
    } }
    fn close(&mut self, result: i32) -> Step { unsafe {
        self.drop_file();
        if self.skip { Ok(()) } else { check(call!(self.cb, 7, (i32), result)) }
    } }
    fn drop_file(&mut self) { if !self.file.is_null() { unsafe { release(std::mem::replace(&mut self.file, null_mut())) } } }
}
impl Drop for Out { fn drop(&mut self) { self.drop_file() } }

// ponytail: a file that is skipped ("don't overwrite") is still unpacked if others are not; ask for all of them first if that is ever slow
fn extract(o: &mut Open, ids: &[u32], test: bool, cb: *mut c_void) -> Step {
    let ix = &o.ix;
    let units = |i: u32| &ix.files[i as usize].1;
    let order: Vec<u32> = ids.iter().flat_map(|&i| units(i).iter().copied()).collect();
    check(unsafe { call!(cb, 3, (u64), ids.iter().map(|&i| o.size(i as usize)).sum()) })?;
    check(o.src.seek(o.blocks))?;
    let mut out = Out { cb, test, file: null_mut(), skip: false, done: 0 };
    let mut rest = ids.iter();
    let Some(&first) = rest.next() else { return Ok(()) };
    out.open(first)?;
    let (mut left, mut stopped) = (units(first).len(), OK);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let r = stream(ix, &mut o.src, &order, threads, &|_| (), |b| {
        let mut step = || {
            while left == 0 {
                out.close(OK)?;
                let &i = rest.next().ok_or(FAIL)?;
                out.open(i)?;
                left = units(i).len();
            }
            left -= 1;
            out.write(b)
        };
        step().map_err(|hr| { stopped = hr; "stopped".into() })
    });
    check(stopped)?;
    // What isn't there by now is empty, or lost.
    let result = if r.is_ok() { OK } else { DATA_ERROR };
    out.close(result)?;
    for &i in rest {
        out.open(i)?;
        out.close(if units(i).is_empty() { OK } else { result })?;
    }
    Ok(())
}

// ---------- our IInArchive ----------
#[repr(C)]
struct Arc { table: *const Table, refs: AtomicU32, open: Option<Open> }
type This = *mut Arc;
type Info = unsafe extern "system" fn(This, u32, *mut *mut u16, *mut u32, *mut u16) -> Hr;
#[repr(C)]
struct Table {
    query: unsafe extern "system" fn(This, *const Guid, *mut *mut c_void) -> Hr,
    add: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
    open: unsafe extern "system" fn(This, *mut c_void, *const u64, *mut c_void) -> Hr,
    close: unsafe extern "system" fn(This) -> Hr,
    count: unsafe extern "system" fn(This, *mut u32) -> Hr,
    prop: unsafe extern "system" fn(This, u32, u32, *mut Prop) -> Hr,
    extract: unsafe extern "system" fn(This, *const u32, u32, i32, *mut c_void) -> Hr,
    arc_prop: unsafe extern "system" fn(This, u32, *mut Prop) -> Hr,
    props: unsafe extern "system" fn(This, *mut u32) -> Hr,
    info: Info,
    arc_props: unsafe extern "system" fn(This, *mut u32) -> Hr,
    arc_info: Info,
}
static TABLE: Table = Table { query, add, release: unref, open, close, count, prop, extract: extract_, arc_prop, props, info, arc_props, arc_info };

const PATH: u32 = 3;
const SIZE: u32 = 7;
const PACKED: u32 = 8;
const METHOD: u32 = 22;
const BLOCKS: u32 = 38;
const PHYSICAL: u32 = 44;
const PROPS: [(u32, u16); 4] = [(PATH, 8), (SIZE, 21), (PACKED, 21), (METHOD, 8)]; // and their types
const ARC_PROPS: [(u32, u16); 2] = [(METHOD, 8), (BLOCKS, 19)];

/// (A panic must not leave the DLL.)
fn guard(f: impl FnOnce() -> Hr) -> Hr { catch_unwind(AssertUnwindSafe(f)).unwrap_or(FAIL) }

unsafe extern "system" fn query(t: This, id: *const Guid, out: *mut *mut c_void) -> Hr {
    *out = null_mut();
    if *id != UNKNOWN && *id != IN_ARCHIVE { return NOINTERFACE }
    add(t);
    *out = t as _;
    OK
}
unsafe extern "system" fn add(t: This) -> u32 { (*t).refs.fetch_add(1, SeqCst) + 1 }
unsafe extern "system" fn unref(t: This) -> u32 {
    let n = (*t).refs.fetch_sub(1, SeqCst) - 1;
    if n == 0 { drop(Box::from_raw(t)) }
    n
}
unsafe extern "system" fn open(t: This, src: *mut c_void, _: *const u64, _: *mut c_void) -> Hr {
    guard(|| {
        (*t).open = None;
        add_ref(src);
        let mut src = In(src);
        let mut head = [0; 10];
        if src.seek(0) != OK || src.read_exact(&mut head).is_err() || src.seek(0) != OK { return FALSE }
        let Ok(ix) = Index::read(&mut src) else { return FALSE };
        let blocks = 18 + u32::from_le_bytes(head[6..].try_into().unwrap()) as u64;
        (*t).open = Some(Open { ix, src, blocks });
        OK
    })
}
unsafe extern "system" fn close(t: This) -> Hr { (*t).open = None; OK }
unsafe extern "system" fn count(t: This, n: *mut u32) -> Hr { *n = (*t).open.as_ref().map_or(0, |o| o.ix.files.len() as u32); OK }
unsafe extern "system" fn prop(t: This, i: u32, id: u32, v: *mut Prop) -> Hr {
    guard(|| {
        let Some(o) = (*t).open.as_ref().filter(|o| (i as usize) < o.ix.files.len()) else { return INVALIDARG };
        match id {
            PATH => (*v).str(&o.ix.files[i as usize].0),
            SIZE => (*v).u64(o.size(i as usize)),
            PACKED if o.ix.files.len() == 1 => (*v).u64(o.packed()), // (else they share blocks)
            METHOD => (*v).str(o.method()),
            _ => (),
        }
        OK
    })
}
unsafe extern "system" fn arc_prop(t: This, id: u32, v: *mut Prop) -> Hr {
    guard(|| {
        let Some(o) = &(*t).open else { return OK };
        match id {
            PHYSICAL => (*v).u64(o.blocks + o.packed()),
            METHOD => (*v).str(o.method()),
            BLOCKS => (*v).u32(o.ix.blocks.len() as u32),
            _ => (),
        }
        OK
    })
}
unsafe extern "system" fn extract_(t: This, ids: *const u32, n: u32, test: i32, cb: *mut c_void) -> Hr {
    guard(|| {
        let Some(o) = &mut (*t).open else { return FAIL };
        let files = o.ix.files.len() as u32;
        let ids: Vec<u32> = if n == u32::MAX { (0..files).collect() } else if n == 0 { vec![] } else { std::slice::from_raw_parts(ids, n as usize).to_vec() };
        if ids.iter().any(|i| *i >= files) { return INVALIDARG }
        extract(o, &ids, test != 0, cb).err().unwrap_or(OK)
    })
}
unsafe fn describe(list: &[(u32, u16)], i: u32, name: *mut *mut u16, id: *mut u32, vt: *mut u16) -> Hr {
    let Some(p) = list.get(i as usize) else { return INVALIDARG };
    (*name, *id, *vt) = (null_mut(), p.0, p.1);
    OK
}
unsafe extern "system" fn props(_: This, n: *mut u32) -> Hr { *n = PROPS.len() as u32; OK }
unsafe extern "system" fn info(_: This, i: u32, name: *mut *mut u16, id: *mut u32, vt: *mut u16) -> Hr { describe(&PROPS, i, name, id, vt) }
unsafe extern "system" fn arc_props(_: This, n: *mut u32) -> Hr { *n = ARC_PROPS.len() as u32; OK }
unsafe extern "system" fn arc_info(_: This, i: u32, name: *mut *mut u16, id: *mut u32, vt: *mut u16) -> Hr { describe(&ARC_PROPS, i, name, id, vt) }

// ---------- what the DLL exports ----------
#[no_mangle]
pub unsafe extern "system" fn GetNumberOfFormats(n: *mut u32) -> Hr { *n = 1; OK }
#[no_mangle]
pub unsafe extern "system" fn GetHandlerProperty2(i: u32, id: u32, v: *mut Prop) -> Hr {
    if i != 0 { return INVALIDARG }
    match id {
        0 => (*v).str("midz"),
        1 => (*v).bytes(&CLASS),
        2 => (*v).str("midz"), // the extension
        6 => (*v).bytes(midz::MAGIC),
        11 => (*v).u32(0), // flags
        _ => (),
    }
    OK
}
#[no_mangle]
pub unsafe extern "system" fn CreateObject(class: *const Guid, id: *const Guid, out: *mut *mut c_void) -> Hr {
    *out = null_mut();
    if *class != CLASS { return NOCLASS }
    if *id != IN_ARCHIVE { return NOINTERFACE }
    *out = Box::into_raw(Box::new(Arc { table: &TABLE, refs: AtomicU32::new(1), open: None })) as _;
    OK
}
