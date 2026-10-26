//! Core Audio's public AudioObject API. Only output volume/mute properties
//! are writable; no input, routing, privacy or device selection is exposed.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    ffi::{c_char, c_void},
    mem::size_of,
    ptr,
};

const SYSTEM: u32 = 1;
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const OUTPUT: u32 = u32::from_be_bytes(*b"outp");
const DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"dOut");
const UID: u32 = u32::from_be_bytes(*b"uid ");
const NAME: u32 = u32::from_be_bytes(*b"lnam");
const ALIVE: u32 = u32::from_be_bytes(*b"livn");
const VOLUME: u32 = u32::from_be_bytes(*b"volm");
const MUTE: u32 = u32::from_be_bytes(*b"mute");
const STREAMS: u32 = u32::from_be_bytes(*b"slay");

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}
#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(object: u32, address: *const Address) -> u8;
    fn AudioObjectIsPropertySettable(
        object: u32,
        address: *const Address,
        settable: *mut u8,
    ) -> i32;
    fn AudioObjectGetPropertyDataSize(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
    fn CFGetTypeID(object: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringGetLength(string: *const c_void) -> isize;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        capacity: isize,
        encoding: u32,
    ) -> u8;
}

pub struct CoreAudio;
fn address(selector: u32, scope: u32, element: u32) -> Address {
    Address {
        selector,
        scope,
        element,
    }
}
fn check(status: i32) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(Error::Unavailable(format!(
            "Core Audio output control is unavailable (status {status})"
        )))
    }
}
fn read<T: Default>(object: u32, address: &Address) -> Result<T> {
    let mut value = T::default();
    let mut bytes = size_of::<T>() as u32;
    // SAFETY: the selected public property has exactly T's documented ABI;
    // the output buffer and its in/out byte count remain valid for the call.
    check(unsafe {
        AudioObjectGetPropertyData(
            object,
            address,
            0,
            ptr::null(),
            &mut bytes,
            ptr::from_mut(&mut value).cast(),
        )
    })?;
    if bytes != size_of::<T>() as u32 {
        return Err(Error::InvalidData(
            "Core Audio returned an incomplete property".into(),
        ));
    }
    Ok(value)
}
fn string(object: u32, selector: u32) -> Result<String> {
    let value: *const c_void = read(object, &address(selector, GLOBAL, 0))?;
    if value.is_null() {
        return Err(Error::InvalidData(
            "Core Audio returned a missing device identity".into(),
        ));
    }
    struct Owned(*const c_void);
    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }
    let owned = Owned(value);
    // The documented CFString result is retained for the caller. Check its
    // type and length, copy into a bounded buffer, then release it on all paths.
    if unsafe { CFGetTypeID(owned.0) != CFStringGetTypeID() } {
        return Err(Error::InvalidData(
            "Core Audio device identity is not a string".into(),
        ));
    }
    let length = unsafe { CFStringGetLength(owned.0) };
    if !(1..=1024).contains(&length) {
        return Err(Error::InvalidData(
            "Core Audio device identity exceeds its bound".into(),
        ));
    }
    let mut bytes = vec![0_u8; 4097];
    if unsafe {
        CFStringGetCString(
            owned.0,
            bytes.as_mut_ptr().cast(),
            bytes.len() as isize,
            0x0800_0100,
        )
    } == 0
    {
        return Err(Error::InvalidData(
            "Core Audio device identity is not bounded UTF-8".into(),
        ));
    }
    let end = bytes
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| Error::InvalidData("Core Audio string has no terminator".into()))?;
    String::from_utf8(bytes[..end].to_vec())
        .map_err(|_| Error::InvalidData("Core Audio device identity is not UTF-8".into()))
}
fn writable(object: u32, property: &Address) -> bool {
    let mut settable = 0;
    unsafe {
        AudioObjectHasProperty(object, property) != 0
            && AudioObjectIsPropertySettable(object, property, &mut settable) == 0
            && settable != 0
    }
}
fn channels(object: u32) -> Result<u32> {
    let property = address(STREAMS, OUTPUT, 0);
    let mut bytes = 0;
    check(unsafe {
        AudioObjectGetPropertyDataSize(object, &property, 0, ptr::null(), &mut bytes)
    })?;
    if !(4..=1032).contains(&bytes) || size_of::<usize>() != 8 {
        return Err(Error::InvalidData(
            "Audio output stream topology exceeds its bound".into(),
        ));
    }
    // An AudioBufferList has a UInt32 count, padding to 8-byte alignment and
    // 16-byte AudioBuffer entries on macOS's supported 64-bit targets. Never
    // dereference the audio data pointers returned inside those entries.
    let mut buffer = vec![0_u64; (bytes as usize).div_ceil(8)];
    let capacity = bytes;
    check(unsafe {
        AudioObjectGetPropertyData(
            object,
            &property,
            0,
            ptr::null(),
            &mut bytes,
            buffer.as_mut_ptr().cast(),
        )
    })?;
    if bytes > capacity || bytes < 4 {
        return Err(Error::InvalidData(
            "Audio output topology changed during inspection".into(),
        ));
    }
    let count = (buffer[0] & 0xffff_ffff) as usize;
    if count > 64 || (count > 0 && (bytes as usize) < 8 + count * 16) {
        return Err(Error::InvalidData(
            "Audio output buffer list is incomplete".into(),
        ));
    }
    let mut total = 0_u32;
    for index in 0..count {
        let value = unsafe {
            ptr::read_unaligned(
                buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(8 + index * 16)
                    .cast::<u32>(),
            )
        };
        total = total
            .checked_add(value)
            .filter(|total| *total <= 64)
            .ok_or_else(|| {
                Error::InvalidData("Audio output channel count exceeds its bound".into())
            })?;
    }
    Ok(total)
}
fn controls(object: u32, selector: u32) -> Result<Vec<u32>> {
    if writable(object, &address(selector, OUTPUT, 0)) {
        return Ok(vec![0]);
    }
    let channels = channels(object)?;
    if channels == 0 {
        return Ok(vec![]);
    }
    let candidates = (1..=channels).collect::<Vec<_>>();
    // Never alter only part of a multichannel output. Unsupported fixed-gain
    // devices are reported as such, rather than pretending to set their level.
    if candidates
        .iter()
        .all(|channel| writable(object, &address(selector, OUTPUT, *channel)))
    {
        Ok(candidates)
    } else {
        Ok(vec![])
    }
}
fn require_current(device: &AudioState) -> Result<()> {
    let current = read::<u32>(SYSTEM, &address(DEFAULT_OUTPUT, GLOBAL, 0))?;
    if current != device.device_id
        || read::<u32>(current, &address(ALIVE, GLOBAL, 0))? != 1
        || format!("{:x}", Sha256::digest(string(current, UID)?.as_bytes())) != device.uid_sha256
    {
        return Err(Error::Changed(
            "The approved default output device changed".into(),
        ));
    }
    Ok(())
}
impl CoreAudio {
    pub fn snapshot(&self) -> Result<AudioState> {
        let device = read::<u32>(SYSTEM, &address(DEFAULT_OUTPUT, GLOBAL, 0))?;
        if device == 0 || read::<u32>(device, &address(ALIVE, GLOBAL, 0))? != 1 {
            return Err(Error::Unavailable(
                "No live default audio output is available".into(),
            ));
        }
        let uid = string(device, UID)?;
        let mut state = AudioState {
            device_id: device,
            uid_sha256: format!("{:x}", Sha256::digest(uid.as_bytes())),
            name: string(device, NAME)?,
            volumes: vec![],
            mutes: vec![],
        };
        for channel in controls(device, VOLUME)? {
            state.volumes.push(ChannelVolume {
                channel,
                value: read(device, &address(VOLUME, OUTPUT, channel))?,
            });
        }
        for channel in controls(device, MUTE)? {
            let value = read::<u32>(device, &address(MUTE, OUTPUT, channel))?;
            if value > 1 {
                return Err(Error::InvalidData("Audio mute is not a Boolean".into()));
            }
            state.mutes.push(ChannelMute {
                channel,
                value: value == 1,
            });
        }
        state.validate()?;
        require_current(&state)?;
        Ok(state)
    }
    pub fn set_volume(&self, device: &AudioState, channel: u32, value: f32) -> Result<()> {
        require_current(device)?;
        let property = address(VOLUME, OUTPUT, channel);
        if !value.is_finite()
            || !(0.0..=1.0).contains(&value)
            || !device.volumes.iter().any(|v| v.channel == channel)
            || !writable(device.device_id, &property)
        {
            return Err(Error::Rejected(
                "The approved output volume control is not writable".into(),
            ));
        }
        check(unsafe {
            AudioObjectSetPropertyData(
                device.device_id,
                &property,
                0,
                ptr::null(),
                size_of::<f32>() as u32,
                ptr::from_ref(&value).cast(),
            )
        })
    }
    pub fn set_mute(&self, device: &AudioState, channel: u32, value: bool) -> Result<()> {
        require_current(device)?;
        let property = address(MUTE, OUTPUT, channel);
        if !device.mutes.iter().any(|v| v.channel == channel)
            || !writable(device.device_id, &property)
        {
            return Err(Error::Rejected(
                "The approved output mute control is not writable".into(),
            ));
        }
        let value = u32::from(value);
        check(unsafe {
            AudioObjectSetPropertyData(
                device.device_id,
                &property,
                0,
                ptr::null(),
                size_of::<u32>() as u32,
                ptr::from_ref(&value).cast(),
            )
        })
    }
}
