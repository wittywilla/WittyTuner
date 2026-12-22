// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The one place with `unsafe`: Linux ioctls for the DVB and V4L2 devices (linux/dvb/frontend.h, dmx.h and
//! videodev2.h). Every unsafe block says why it holds; the functions around them are safe to call, because
//! the request number is built from the size of the argument it is given.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::fd::AsRawFd;

const IOC_NONE: u64 = 0;
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;

/// The kernel's `_IOC`: direction, type, number, argument size.
const fn ioc(dir: u64, typ: u8, nr: u8, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((typ as u64) << 8) | nr as u64
}

/// Calls an ioctl whose argument is a `T` the kernel reads (`write`), fills in (`read`), or both.
fn call<T>(file: &File, dir: u64, typ: u8, nr: u8, arg: &mut T) -> io::Result<()> {
    let req = ioc(dir, typ, nr, size_of::<T>());
    // SAFETY: `arg` is a valid, exclusive reference to a `T`, and the request number carries `size_of::<T>()`
    // as its argument size, so the kernel reads and writes at most that many bytes of it. The descriptor is
    // owned by `file`, which outlives the call.
    let r = unsafe { libc::ioctl(file.as_raw_fd(), req as libc::Ioctl, std::ptr::from_mut(arg)) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

// ---------------------------------------------------------------------------------------------------------
// Frontend and demux
// ---------------------------------------------------------------------------------------------------------

/// Property commands (DTV_*).
pub(super) mod cmd {
    pub const TUNE: u32 = 1;
    pub const CLEAR: u32 = 2;
    pub const FREQUENCY: u32 = 3;
    pub const MODULATION: u32 = 4;
    pub const BANDWIDTH_HZ: u32 = 5;
    pub const INVERSION: u32 = 6;
    pub const SYMBOL_RATE: u32 = 8;
    pub const INNER_FEC: u32 = 9;
    pub const VOLTAGE: u32 = 10;
    pub const TONE: u32 = 11;
    pub const DELIVERY_SYSTEM: u32 = 17;
}

/// Delivery systems (fe_delivery_system).
pub(super) mod delivery {
    pub const DVBC_ANNEX_A: u32 = 1;
    pub const DVBC_ANNEX_B: u32 = 2;
    pub const DVBT: u32 = 3;
    pub const DVBS: u32 = 5;
    pub const DVBS2: u32 = 6;
    pub const ISDBT: u32 = 8;
    pub const ATSC: u32 = 11;
    pub const DVBT2: u32 = 16;
}

/// Modulations (fe_modulation), and the other values the properties take.
pub(super) mod val {
    pub const QAM_AUTO: u32 = 6;
    pub const VSB_8: u32 = 7;
    pub const INVERSION_AUTO: u32 = 2;
    pub const FEC_AUTO: u32 = 9;
    pub const VOLTAGE_13: u32 = 0;
    pub const VOLTAGE_18: u32 = 1;
    pub const TONE_ON: u32 = 0;
    pub const TONE_OFF: u32 = 1;
}

const HAS_LOCK: u32 = 0x10;
const DMX_OUT_TS_TAP: u32 = 2; // to the dvr device
const DMX_IN_FRONTEND: u32 = 0;
const ALL_PIDS: u16 = 0x2000;
const DMX_IMMEDIATE_START: u32 = 4;
const DMX_PES_OTHER: u32 = 20;

/// The kernel's packed `struct dtv_property`: command, three reserved words, a 56-byte union (52 on 32-bit
/// systems), and a result.
#[repr(C, packed)]
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub(super) struct DtvProperty {
    cmd: u32,
    reserved: [u32; 3],
    data: u32,
    rest: [u8; 32 + 4 + 12 + size_of::<usize>() - 4],
    result: i32,
}

/// One property: a command and its value.
pub(super) fn prop(cmd: u32, v: u32) -> DtvProperty {
    DtvProperty { cmd, reserved: [0; 3], data: v, rest: [0; 32 + 4 + 12 + size_of::<usize>() - 4], result: 0 }
}

#[repr(C)]
struct DtvProperties {
    num: u32,
    props: *mut DtvProperty,
}

#[repr(C)]
struct DmxPesFilter {
    pid: u16,
    input: u32,
    output: u32,
    pes_type: u32,
    flags: u32,
}

/// Sets frontend properties (FE_SET_PROPERTY).
pub(super) fn set_props(fe: &File, props: &mut [DtvProperty]) -> io::Result<()> {
    let mut ps = DtvProperties { num: props.len() as u32, props: props.as_mut_ptr() };
    // `call` is safe; the kernel reads `num` properties through the pointer, which points at `props`, a
    // live exclusive slice of exactly that length.
    call(fe, IOC_WRITE, b'o', 82, &mut ps)
}

/// Whether the frontend has a lock (FE_READ_STATUS).
pub(super) fn has_lock(fe: &File) -> bool {
    let mut status = 0u32;
    call(fe, IOC_READ, b'o', 69, &mut status).is_ok() && status & HAS_LOCK != 0
}

/// The kernel's `struct dvb_diseqc_master_cmd`: up to six bytes and how many of them count.
#[repr(C)]
struct DiseqcMasterCmd {
    msg: [u8; 6],
    msg_len: u8,
}

/// Calls a frontend request that takes a number by value.
fn call_value(fe: &File, nr: u8, value: u32) -> io::Result<()> {
    let req = ioc(IOC_NONE, b'o', nr, 0);
    // SAFETY: the three requests this is used for (FE_DISEQC_SEND_BURST, FE_SET_TONE, FE_SET_VOLTAGE) take
    // their argument by value, so the kernel dereferences nothing. The descriptor is owned by `fe`.
    let r = unsafe { libc::ioctl(fe.as_raw_fd(), req as libc::Ioctl, libc::c_ulong::from(value)) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Sends a DiSEqC message (FE_DISEQC_SEND_MASTER_CMD).
pub(super) fn send_diseqc(fe: &File, message: &[u8]) -> io::Result<()> {
    let mut c = DiseqcMasterCmd { msg: [0; 6], msg_len: message.len() as u8 };
    c.msg.get_mut(..message.len()).ok_or(io::ErrorKind::InvalidInput)?.copy_from_slice(message);
    call(fe, IOC_WRITE, b'o', 63, &mut c)
}

/// Sends tone burst B or A (FE_DISEQC_SEND_BURST).
pub(super) fn send_burst(fe: &File, b: bool) -> io::Result<()> {
    call_value(fe, 65, u32::from(b))
}

/// Turns the continuous 22 kHz tone on or off (FE_SET_TONE).
pub(super) fn set_tone(fe: &File, on: bool) -> io::Result<()> {
    call_value(fe, 66, if on { val::TONE_ON } else { val::TONE_OFF })
}

/// Chooses 18 V or 13 V (FE_SET_VOLTAGE).
pub(super) fn set_voltage(fe: &File, high: bool) -> io::Result<()> {
    call_value(fe, 67, if high { val::VOLTAGE_18 } else { val::VOLTAGE_13 })
}

/// Asks the demux for a bigger buffer, so a busy machine does not drop packets (DMX_SET_BUFFER_SIZE).
pub(super) fn set_demux_buffer(dmx: &File, bytes: usize) {
    let req = ioc(IOC_NONE, b'o', 45, 0);
    // SAFETY: this request takes its argument by value (a size), not by pointer, so nothing is dereferenced.
    // The descriptor is owned by `dmx`. A failure only means the default buffer stays, so it is ignored.
    let _ = unsafe { libc::ioctl(dmx.as_raw_fd(), req as libc::Ioctl, bytes as libc::c_ulong) };
}

/// Sends the whole transport stream to the dvr device (DMX_SET_PES_FILTER, all PIDs).
pub(super) fn start_all_pids(dmx: &File) -> io::Result<()> {
    let mut f =
        DmxPesFilter { pid: ALL_PIDS, input: DMX_IN_FRONTEND, output: DMX_OUT_TS_TAP, pes_type: DMX_PES_OTHER, flags: DMX_IMMEDIATE_START };
    call(dmx, IOC_WRITE, b'o', 44, &mut f)
}

// ---------------------------------------------------------------------------------------------------------
// V4L2
// ---------------------------------------------------------------------------------------------------------

/// The kernel's `struct v4l2_frequency`: 44 bytes.
#[repr(C)]
struct V4l2Frequency {
    tuner: u32,
    typ: u32,
    freq: u32,
    reserved: [u32; 8],
}

const TUNER_ANALOG_TV: u32 = 2;

/// Chooses the input (VIDIOC_S_INPUT) and, for a tuner, the frequency in units of 62.5 kHz
/// (VIDIOC_S_FREQUENCY).
pub(crate) fn set_v4l2(device: &str, input: i32, mhz: f64) -> io::Result<()> {
    let f = std::fs::OpenOptions::new().read(true).write(true).open(device)?;
    let mut inp = input;
    call(&f, IOC_READ | IOC_WRITE, b'V', 39, &mut inp)?;
    if mhz <= 0.0 {
        return Ok(());
    }
    let mut fr = V4l2Frequency { tuner: 0, typ: TUNER_ANALOG_TV, freq: (mhz * 16.0 + 0.5) as u32, reserved: [0; 8] };
    call(&f, IOC_WRITE, b'V', 57, &mut fr)
}

/// Hands the opened DVR device to tokio, to be woken when it has packets.
#[cfg(target_os = "linux")]
pub(super) fn async_fd(dvr: File) -> io::Result<tokio::io::unix::AsyncFd<File>> {
    // SAFETY: the AsyncFd owns `dvr`, an open File, so its descriptor stays open and names the same
    // device until the AsyncFd is dropped, and File::as_raw_fd always returns that descriptor.
    Ok(unsafe { tokio::io::unix::AsyncFd::register(dvr) }?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request numbers the Go code wrote by hand.
    #[test]
    fn request_numbers_match_the_kernels() {
        assert_eq!(ioc(IOC_READ | IOC_WRITE, b'V', 39, 4), 0xc004_5627);
        assert_eq!(ioc(IOC_WRITE, b'V', 57, size_of::<V4l2Frequency>()), 0x402c_5639);
        assert_eq!(size_of::<V4l2Frequency>(), 44);
        assert_eq!(ioc(IOC_WRITE, b'o', 63, size_of::<DiseqcMasterCmd>()), 0x4007_6f3f);
        assert_eq!((ioc(IOC_NONE, b'o', 65, 0), ioc(IOC_NONE, b'o', 66, 0), ioc(IOC_NONE, b'o', 67, 0)), (0x6f41, 0x6f42, 0x6f43));
        assert_eq!(size_of::<DtvProperty>(), 4 + 12 + 56 + 4 - if size_of::<usize>() == 4 { 4 } else { 0 });
    }
}
