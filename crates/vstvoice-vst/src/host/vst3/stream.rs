use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io::{Cursor, Write},
    ptr, slice,
};

use ::vst3::{
    Class, ComWrapper,
    Steinberg::{
        IBStream,
        IBStream_::IStreamSeekMode_::{
            kIBSeekCur as SEEK_CURRENT, kIBSeekEnd as SEEK_END, kIBSeekSet as SEEK_START,
        },
        IBStreamTrait, kInvalidArgument, kNotImplemented as NOT_IMPLEMENTED, kOutOfMemory,
        kResultFalse as RESULT_FALSE, kResultOk as RESULT_OK, tresult,
    },
};

use crate::state::MAX_STATE_BYTES;

#[derive(Default)]
struct MemoryStream {
    data: RefCell<Cursor<Vec<u8>>>,
    exceeded_limit: Cell<bool>,
}

impl Class for MemoryStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemoryStream {
    unsafe fn read(&self, buffer: *mut c_void, size: i32, read: *mut i32) -> tresult {
        if size < 0 || (size != 0 && buffer.is_null()) {
            return kInvalidArgument;
        }
        let count = if size == 0 {
            0
        } else {
            let mut cursor = self.data.borrow_mut();
            let start = cursor.position() as usize;
            let count = cursor
                .get_ref()
                .len()
                .saturating_sub(start)
                .min(size as usize);
            if count > 0 {
                unsafe {
                    ptr::copy_nonoverlapping(
                        cursor.get_ref().as_ptr().add(start),
                        buffer.cast(),
                        count,
                    );
                }
                cursor.set_position((start + count) as u64);
            }
            count as i32
        };
        if !read.is_null() {
            unsafe { read.write(count) };
        }
        RESULT_OK
    }

    unsafe fn write(&self, buffer: *mut c_void, size: i32, written: *mut i32) -> tresult {
        if !written.is_null() {
            unsafe { written.write(0) };
        }
        if size < 0 || (size != 0 && buffer.is_null()) {
            return kInvalidArgument;
        }
        if size == 0 {
            return RESULT_OK;
        }
        let mut cursor = self.data.borrow_mut();
        if cursor.position() + size as u64 > MAX_STATE_BYTES as u64 {
            self.exceeded_limit.set(true);
            return kOutOfMemory;
        }
        let bytes = unsafe { slice::from_raw_parts(buffer.cast(), size as usize) };
        if cursor.write_all(bytes).is_err() {
            return RESULT_FALSE;
        }
        if !written.is_null() {
            unsafe { written.write(size) };
        }
        RESULT_OK
    }

    unsafe fn seek(&self, offset: i64, mode: i32, result: *mut i64) -> tresult {
        let mut cursor = self.data.borrow_mut();
        let start = match mode as u32 {
            SEEK_START => 0,
            SEEK_CURRENT => cursor.position() as i64,
            SEEK_END => cursor.get_ref().len() as i64,
            _ => return kInvalidArgument,
        };
        let Some(position) = start.checked_add(offset) else {
            return kInvalidArgument;
        };
        if !(0..=MAX_STATE_BYTES as i64).contains(&position) {
            return kInvalidArgument;
        }
        cursor.set_position(position as u64);
        if !result.is_null() {
            unsafe { result.write(position) };
        }
        RESULT_OK
    }

    unsafe fn tell(&self, position: *mut i64) -> tresult {
        if position.is_null() {
            return kInvalidArgument;
        }
        unsafe { position.write(self.data.borrow().position() as i64) };
        RESULT_OK
    }
}

pub(super) fn capture(
    call: impl FnOnce(*mut IBStream) -> tresult,
) -> Result<Option<Vec<u8>>, String> {
    let stream = ComWrapper::new(MemoryStream::default());
    let result = call(stream.as_com_ref::<IBStream>().unwrap().as_ptr());
    if stream.exceeded_limit.get() {
        return Err("The VST3 plugin state exceeds the size limit.".into());
    }
    match result {
        RESULT_OK => Ok(Some(std::mem::take(stream.data.borrow_mut().get_mut()))),
        NOT_IMPLEMENTED | RESULT_FALSE => Ok(None),
        _ => Err("The VST3 plugin could not save its state.".into()),
    }
}

pub(super) fn restore(bytes: &[u8], call: impl FnOnce(*mut IBStream) -> tresult) -> tresult {
    let stream = ComWrapper::new(MemoryStream {
        data: RefCell::new(Cursor::new(bytes.to_vec())),
        ..MemoryStream::default()
    });
    call(stream.as_com_ref::<IBStream>().unwrap().as_ptr())
}
