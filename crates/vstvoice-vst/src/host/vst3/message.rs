use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    ptr, slice,
    sync::Mutex,
};

use ::vst3::{
    Class, ComWrapper,
    Steinberg::{
        TUID,
        Vst::{
            IAttributeList, IAttributeList_iid, IAttributeListTrait, IMessage, IMessage_iid,
            IMessageTrait,
        },
        kInvalidArgument, kNotImplemented, kResultFalse, kResultOk, tresult,
    },
};

pub(super) unsafe fn create_instance(
    class: *mut TUID,
    iid: *mut TUID,
    object: *mut *mut c_void,
) -> tresult {
    let (Some(class), Some(iid), Some(object)) =
        (unsafe { (class.as_ref(), iid.as_ref(), object.as_mut()) })
    else {
        return kInvalidArgument;
    };
    *object = if *class == IMessage_iid && *iid == IMessage_iid {
        ComWrapper::new(Message::default())
            .to_com_ptr::<IMessage>()
            .unwrap()
            .into_raw()
            .cast()
    } else if *class == IAttributeList_iid && *iid == IAttributeList_iid {
        ComWrapper::new(Attributes::default())
            .to_com_ptr::<IAttributeList>()
            .unwrap()
            .into_raw()
            .cast()
    } else {
        *object = ptr::null_mut();
        return kNotImplemented;
    };
    kResultOk
}

struct Message {
    id: Mutex<CString>,
    attributes: ComWrapper<Attributes>,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            id: Mutex::default(),
            attributes: ComWrapper::new(Attributes::default()),
        }
    }
}

impl Class for Message {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for Message {
    unsafe fn getMessageID(&self) -> *const c_char {
        self.id.lock().unwrap().as_ptr()
    }

    unsafe fn setMessageID(&self, id: *const c_char) {
        if !id.is_null() {
            *self.id.lock().unwrap() = unsafe { CStr::from_ptr(id) }.to_owned();
        }
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        self.attributes
            .as_com_ref::<IAttributeList>()
            .unwrap()
            .as_ptr()
    }
}

enum Attribute {
    Integer(i64),
    Float(f64),
    Text(Vec<u16>),
    Binary(Vec<u8>),
}

#[derive(Default)]
struct Attributes(Mutex<HashMap<Vec<u8>, Attribute>>);

impl Class for Attributes {
    type Interfaces = (IAttributeList,);
}

impl Attributes {
    unsafe fn set(&self, id: *const c_char, value: Attribute) -> tresult {
        if id.is_null() {
            return kInvalidArgument;
        }
        let key = unsafe { CStr::from_ptr(id) }.to_bytes().to_vec();
        self.0.lock().unwrap().insert(key, value);
        kResultOk
    }

    unsafe fn get(
        &self,
        id: *const c_char,
        read: impl FnOnce(&Attribute) -> Option<()>,
    ) -> tresult {
        if id.is_null() {
            return kInvalidArgument;
        }
        let key = unsafe { CStr::from_ptr(id) }.to_bytes();
        if self.0.lock().unwrap().get(key).and_then(read).is_some() {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

impl IAttributeListTrait for Attributes {
    unsafe fn setInt(&self, id: *const c_char, value: i64) -> tresult {
        unsafe { self.set(id, Attribute::Integer(value)) }
    }

    unsafe fn getInt(&self, id: *const c_char, value: *mut i64) -> tresult {
        unsafe {
            self.get(id, |attribute| {
                let Attribute::Integer(stored) = attribute else {
                    return None;
                };
                *value.as_mut()? = *stored;
                Some(())
            })
        }
    }

    unsafe fn setFloat(&self, id: *const c_char, value: f64) -> tresult {
        unsafe { self.set(id, Attribute::Float(value)) }
    }

    unsafe fn getFloat(&self, id: *const c_char, value: *mut f64) -> tresult {
        unsafe {
            self.get(id, |attribute| {
                let Attribute::Float(stored) = attribute else {
                    return None;
                };
                *value.as_mut()? = *stored;
                Some(())
            })
        }
    }

    unsafe fn setString(&self, id: *const c_char, text: *const u16) -> tresult {
        if text.is_null() {
            return kInvalidArgument;
        }
        let units = (0..)
            .map(|index| unsafe { *text.add(index) })
            .take_while(|&unit| unit != 0);
        unsafe { self.set(id, Attribute::Text(units.collect())) }
    }

    unsafe fn getString(&self, id: *const c_char, text: *mut u16, bytes: u32) -> tresult {
        let capacity = bytes as usize / size_of::<u16>();
        if text.is_null() || capacity == 0 {
            return kInvalidArgument;
        }
        unsafe {
            self.get(id, |attribute| {
                let Attribute::Text(stored) = attribute else {
                    return None;
                };
                let count = stored.len().min(capacity - 1);
                ptr::copy_nonoverlapping(stored.as_ptr(), text, count);
                text.add(count).write(0);
                Some(())
            })
        }
    }

    unsafe fn setBinary(&self, id: *const c_char, data: *const c_void, bytes: u32) -> tresult {
        let buffer = if bytes == 0 {
            Vec::new()
        } else if data.is_null() {
            return kInvalidArgument;
        } else {
            unsafe { slice::from_raw_parts(data.cast::<u8>(), bytes as usize) }.to_vec()
        };
        unsafe { self.set(id, Attribute::Binary(buffer)) }
    }

    unsafe fn getBinary(
        &self,
        id: *const c_char,
        data: *mut *const c_void,
        bytes: *mut u32,
    ) -> tresult {
        if data.is_null() || bytes.is_null() {
            return kInvalidArgument;
        }
        unsafe {
            self.get(id, |attribute| {
                let Attribute::Binary(stored) = attribute else {
                    return None;
                };
                data.write(stored.as_ptr().cast());
                bytes.write(stored.len() as u32);
                Some(())
            })
        }
    }
}
