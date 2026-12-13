use std::ptr::{self, NonNull};
use std::{slice, str};

use aitalk_sdk_sys::AITalk_Core_AIKanaContainer;

use crate::engine::Engine;
use crate::error::{Result, to_result};

pub struct AiKanaContainer {
    engine: &'static Engine,
    ptr: NonNull<AITalk_Core_AIKanaContainer>,
}

impl AiKanaContainer {
    pub(crate) fn new(engine: &'static Engine, ptr: NonNull<AITalk_Core_AIKanaContainer>) -> Self {
        Self { engine, ptr }
    }

    pub fn aikana(&self) -> Result<String> {
        let mut text = ptr::null();
        let mut size = 0;
        to_result(unsafe {
            (self.engine.sdk.AITalk_Core_AIKanaContainer_getAIKana)(
                self.ptr.as_ptr(),
                &mut text,
                &mut size,
            )
        })?;
        if text.is_null() {
            return Ok(String::new());
        }
        let bytes = unsafe { slice::from_raw_parts(text.cast::<u8>(), size) };
        Ok(str::from_utf8(bytes)?.to_owned())
    }
}

impl Drop for AiKanaContainer {
    fn drop(&mut self) {
        unsafe { (self.engine.sdk.AITalk_Core_AIKanaContainer_delete)(self.ptr.as_ptr()) };
    }
}
