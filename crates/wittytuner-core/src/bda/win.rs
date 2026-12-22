// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The BDA filter graph: network provider, the card's tuner filter, its receiver filter if it has one, a
//! sample grabber that hands the whole transport stream over, and Windows' own demultiplexer, which the
//! network provider listens to. Everything of one graph lives on one thread, which tunes it, waits for a
//! signal, and takes it down when the stream is dropped.
//!
//! Nearly every `unsafe` here is a call to a COM interface through the `windows` crate. They share what makes
//! them sound: COM is started on the thread before the first call and stopped after the last object is gone
//! (`Com`), objects are counted by the crate, and every pointer passed is to a local that outlives the call.

#![allow(unsafe_code, non_snake_case)] // the interfaces keep Microsoft's names

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};
use windows::Win32::Media::DirectShow::Tv::*;
use windows::Win32::Media::DirectShow::*;
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_ATSCNetworkProvider, CLSID_DVBCNetworkProvider, CLSID_DVBSNetworkProvider, CLSID_DVBTNetworkProvider,
    CLSID_FilterGraph, CLSID_MPEG2Demultiplexer, CLSID_NetworkProvider, CLSID_SystemDeviceEnum, MEDIATYPE_Stream,
};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IEnumMoniker, IMoniker,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BOOL, BSTR, GUID, HRESULT, IUnknown, Interface, PCWSTR, implement, interface, w};

use super::{khz, us_channel};
use crate::dish::{self, Feed, Gear, Step};
use crate::dvb::{TuneError, Tuning};
use crate::error::Error;
use crate::tuner::{ByteStream, Found};

/// The most of a stream that waits for a reader: a few seconds. What comes after that is dropped.
const MAX_WAITING: usize = 16 << 20;
/// How long building a graph may take before the card's driver is taken to be stuck.
const BUILD_TIME: Duration = Duration::from_secs(20);
/// The longest a dish motor and the messages to the dish take.
const DISH_TIME: Duration = Duration::from_secs(160);
/// How long to wait for the card's last graph to be taken down.
const TURN: Duration = Duration::from_secs(5);

/// What to tune, and how.
pub(super) struct Ask {
    /// The tuner's name as Windows keeps it, or its friendly name; "" is the first.
    pub device: String,
    /// The LNB's low, high and switch frequencies in kHz.
    pub lnb: (i64, i64, i64),
    /// The same tuning with each modulation worth trying.
    pub tries: Vec<Tuning>,
    /// How long each may take to show a signal.
    pub wait: Duration,
    /// What the dish needs first, for a satellite tuning.
    pub feed: Option<Feed>,
}

type Tuned<T> = Result<T, TuneError>;
type Item = std::io::Result<Bytes>;

// The two filters of qedit.dll, which is part of Windows but no longer in its headers.

const CLSID_SAMPLE_GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
const CLSID_NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);

#[interface("6b652fff-11fe-4fce-92ad-0266b5d7c78f")]
unsafe trait ISampleGrabber: IUnknown {
    fn SetOneShot(&self, one_shot: BOOL) -> HRESULT;
    fn SetMediaType(&self, t: *const AM_MEDIA_TYPE) -> HRESULT;
    fn GetConnectedMediaType(&self, t: *mut AM_MEDIA_TYPE) -> HRESULT;
    fn SetBufferSamples(&self, buffer: BOOL) -> HRESULT;
    fn GetCurrentBuffer(&self, size: *mut i32, buffer: *mut i32) -> HRESULT;
    fn GetCurrentSample(&self, sample: *mut *mut c_void) -> HRESULT;
    fn SetCallback(&self, callback: *mut c_void, which: i32) -> HRESULT;
}

#[interface("0579154a-2b53-4994-b0d0-e773148eff85")]
unsafe trait ISampleGrabberCB: IUnknown {
    fn SampleCB(&self, time: f64, sample: *mut c_void) -> HRESULT;
    fn BufferCB(&self, time: f64, buffer: *const u8, len: i32) -> HRESULT;
}

/// Where the packets go.
struct Flow {
    tx: mpsc::UnboundedSender<Item>,
    waiting: Arc<AtomicUsize>,
    /// Set once there is a signal: what came before is another tuning's.
    live: AtomicBool,
    seen: AtomicU64,
}

#[implement(ISampleGrabberCB)]
struct Sink(Arc<Flow>);

impl ISampleGrabberCB_Impl for Sink_Impl {
    unsafe fn SampleCB(&self, _time: f64, _sample: *mut c_void) -> HRESULT {
        HRESULT(0)
    }

    unsafe fn BufferCB(&self, _time: f64, buffer: *const u8, len: i32) -> HRESULT {
        let n = usize::try_from(len).unwrap_or(0);
        if buffer.is_null() || n == 0 {
            return HRESULT(0);
        }
        self.0.seen.fetch_add(n as u64, Relaxed);
        if self.0.live.load(Relaxed) && self.0.waiting.load(Relaxed) + n <= MAX_WAITING {
            // SAFETY: the grabber lends `len` bytes at `buffer` for the length of this call, and they are
            // copied here.
            let b = Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(buffer, n) });
            self.0.waiting.fetch_add(n, Relaxed);
            let _ = self.0.tx.send(Ok(b)); // the reader may just have gone
        }
        HRESULT(0)
    }
}

/// COM on this thread. It must be the last thing dropped.
struct Com;

impl Com {
    fn start() -> windows::core::Result<Com> {
        // SAFETY: called on a thread of our own, and undone by `Drop` on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: pairs with the CoInitializeEx in `start`; every COM object of this thread is gone by now.
        unsafe { CoUninitialize() }
    }
}

/// What a card's driver said, in words, or that something else is using the card.
fn failed(what: &str, e: &windows::core::Error) -> TuneError {
    // ERROR_BUSY, ERROR_NO_SYSTEM_RESOURCES (what most drivers say of a tuner in use), ERROR_SHARING_VIOLATION
    // and ERROR_DEVICE_IN_USE.
    if [0x8007_00aa_u32, 0x8007_05aa, 0x8007_0020, 0x8007_0964].contains(&(e.code().0 as u32)) {
        return Error::Busy.into();
    }
    Error::msg(format!("{what} ({:#010x})", e.code().0)).into()
}

/// One card, one graph at a time: the next waits until the last is taken down.
fn turn_of(device: &str) -> Arc<tokio::sync::Mutex<()>> {
    static ALL: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    ALL.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner()).entry(device.to_owned()).or_default().clone()
}

/// Tunes a card and hands its multiplex over. Dropping the stream, or this future, takes the graph down.
pub(super) async fn open_tuned(ask: Ask) -> Tuned<(ByteStream, Tuning)> {
    let turn = tokio::time::timeout(TURN, turn_of(&ask.device).lock_owned()).await.map_err(|_| Error::Busy)?;
    let limit = BUILD_TIME
        + ask.wait * u32::try_from(ask.tries.len()).unwrap_or(1)
        + if ask.feed.as_ref().is_some_and(|f| f.aim.is_some()) { DISH_TIME } else { Duration::ZERO };
    let (say, heard) = oneshot::channel();
    // Dropping `keep` is what ends the thread.
    let (keep, stop) = std::sync::mpsc::channel::<()>();
    let (tx, rx) = mpsc::unbounded_channel();
    let waiting = Arc::new(AtomicUsize::new(0));
    let flow = Arc::new(Flow { tx, waiting: waiting.clone(), live: AtomicBool::new(false), seen: AtomicU64::new(0) });
    std::thread::Builder::new()
        .name("tuner".into())
        .spawn(move || {
            let _turn = turn; // held until everything below is gone
            let _com = match Com::start() {
                Ok(c) => c,
                Err(e) => return drop(say.send(Err(failed("Windows' tuner support could not be started", &e)))),
            };
            match tune(&ask, &stop, &flow) {
                Ok((graph, t)) => {
                    if say.send(Ok(t)).is_ok() {
                        graph.watch(&stop, &flow);
                    }
                }
                Err(e) => drop(say.send(Err(e))),
            }
        })
        .map_err(Error::from)?;
    let t = tokio::time::timeout(limit, heard)
        .await
        .map_err(|_| Error::msg("the tuner's driver didn't answer in time"))?
        .map_err(|_| Error::msg("the tuner stopped"))??;
    let s = futures_util::stream::unfold((rx, waiting, keep), |(mut rx, waiting, keep)| async move {
        let item = rx.recv().await?;
        if let Ok(b) = &item {
            waiting.fetch_sub(b.len(), Relaxed);
        }
        Some((item, (rx, waiting, keep)))
    });
    Ok((Box::pin(s), t))
}

/// Which of Windows' tuning spaces to describe the broadcast with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Space {
    Atsc,
    /// US cable for cards that know the digital cable network.
    Cable,
    /// US cable for older cards, which take it as ATSC on a cable input.
    AtscCable,
    Dvb,
    Satellite,
}

fn spaces(system: &str) -> &'static [Space] {
    match system {
        "atsc" => &[Space::Atsc],
        "qam-us" => &[Space::Cable, Space::AtscCable],
        "dvbs" | "dvbs2" => &[Space::Satellite],
        _ => &[Space::Dvb],
    }
}

fn create<T: Interface>(class: &GUID) -> windows::core::Result<T> {
    // SAFETY: see the module's note.
    unsafe { CoCreateInstance(class, None, CLSCTX_INPROC_SERVER) }
}

fn small(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

/// Describes the kind of broadcast.
fn space(kind: Space, system: &str, lnb: (i64, i64, i64)) -> windows::core::Result<ITuningSpace> {
    // SAFETY: see the module's note.
    unsafe {
        let (s, network): (ITuningSpace, GUID) = match kind {
            Space::Atsc | Space::AtscCable => (create(&ATSCTuningSpace)?, ATSC_TERRESTRIAL_TV_NETWORK_TYPE),
            Space::Cable => (create(&DigitalCableTuningSpace)?, DIGITAL_CABLE_NETWORK_TYPE),
            Space::Satellite => (create(&DVBSTuningSpace)?, DVB_SATELLITE_TV_NETWORK_TYPE),
            Space::Dvb if system == "dvbc" => (create(&DVBTuningSpace)?, DVB_CABLE_TV_NETWORK_TYPE),
            Space::Dvb => (create(&DVBTuningSpace)?, DVB_TERRESTRIAL_TV_NETWORK_TYPE),
        };
        s.SetUniqueName(&BSTR::from("WittyTuner"))?;
        s.SetFriendlyName(&BSTR::from("WittyTuner"))?;
        s.Set_NetworkType(&network)?;
        match kind {
            Space::Atsc | Space::AtscCable | Space::Cable => {
                let a: IATSCTuningSpace = s.cast()?;
                a.SetInputType(if kind == Space::Atsc { TunerInputAntenna } else { TunerInputCable })?;
                a.SetCountryCode(0)?;
                a.SetMinChannel(-1)?;
                a.SetMaxChannel(999)?;
                a.SetMinMinorChannel(-1)?;
                a.SetMaxMinorChannel(999)?;
                a.SetMinPhysicalChannel(-1)?;
                a.SetMaxPhysicalChannel(158)?;
                if kind == Space::Cable {
                    let c: IDigitalCableTuningSpace = s.cast()?;
                    c.SetMinMajorChannel(-1)?;
                    c.SetMaxMajorChannel(999)?;
                    c.SetMinSourceID(-1)?;
                    c.SetMaxSourceID(i32::MAX)?;
                }
            }
            Space::Dvb | Space::Satellite => {
                let d: IDVBTuningSpace2 = s.cast()?;
                d.SetSystemType(match system {
                    "dvbc" => DVB_Cable,
                    "dvbs" | "dvbs2" => DVB_Satellite,
                    _ => DVB_Terrestrial,
                })?;
                d.SetNetworkID(-1)?;
                if kind == Space::Satellite {
                    let v: IDVBSTuningSpace = s.cast()?;
                    v.SetLowOscillator(small(lnb.0))?;
                    v.SetHighOscillator(small(lnb.1))?;
                    v.SetLNBSwitch(small(lnb.2))?;
                    v.SetSpectralInversion(BDA_SPECTRAL_INVERSION_NOT_DEFINED)?;
                }
            }
        }
        Ok(s)
    }
}

/// Describes where one multiplex is.
fn request(s: &ITuningSpace, kind: Space, t: &Tuning) -> windows::core::Result<ITuneRequest> {
    // SAFETY: see the module's note.
    unsafe {
        let r = s.CreateTuneRequest()?;
        match kind {
            Space::Atsc | Space::AtscCable | Space::Cable => {
                let a: IATSCChannelTuneRequest = r.cast()?;
                a.SetChannel(-1)?;
                a.SetMinorChannel(-1)?;
                if kind == Space::Cable {
                    let c: IDigitalCableTuneRequest = r.cast()?;
                    c.SetMajorChannel(-1)?;
                    c.SetSourceID(-1)?;
                }
            }
            Space::Dvb | Space::Satellite => {
                let d: IDVBTuneRequest = r.cast()?;
                d.SetONID(-1)?;
                d.SetTSID(-1)?;
                d.SetSID(-1)?;
            }
        }
        // In thousands: Microsoft's pages say symbols per second, but programs that tune real cards give
        // thousands. To be settled with a real card.
        let rate = small(t.symbol_rate / 1000);
        let l: ILocator = match kind {
            Space::Atsc | Space::AtscCable | Space::Cable => {
                let l: IATSCLocator = create(if kind == Space::Cable { &DigitalCableLocator } else { &ATSCLocator })?;
                l.SetPhysicalChannel(us_channel(&t.system, t.frequency).map_or(-1, small))?;
                l.SetTSID(-1)?;
                l.cast()?
            }
            Space::Satellite => {
                let l: IDVBSLocator = create(&DVBSLocator)?;
                l.SetSignalPolarisation(if t.pol == "h" { BDA_POLARISATION_LINEAR_H } else { BDA_POLARISATION_LINEAR_V })?;
                l.SetSymbolRate(rate)?;
                l.cast()?
            }
            Space::Dvb if t.system == "dvbc" => {
                let l: ILocator = create(&DVBCLocator)?;
                l.SetSymbolRate(rate)?;
                l
            }
            Space::Dvb => {
                let l: IDVBTLocator = create(&DVBTLocator)?;
                let mhz = if t.bandwidth > 0 { t.bandwidth / 1_000_000 } else { 8 };
                l.SetBandwidth(small(mhz))?;
                l.cast()?
            }
        };
        l.SetCarrierFrequency(small(khz(t)))?;
        l.SetModulation(match (t.system.as_str(), t.modulation.as_str()) {
            ("dvbs2", "qpsk") => BDA_MOD_NBC_QPSK,
            (_, "qpsk") => BDA_MOD_QPSK,
            (_, "8psk") => BDA_MOD_NBC_8PSK,
            (_, "vsb8") => BDA_MOD_8VSB,
            (_, "qam64") => BDA_MOD_64QAM,
            (_, "qam128") => BDA_MOD_128QAM,
            (_, "qam256") => BDA_MOD_256QAM,
            _ => BDA_MOD_NOT_SET,
        })?;
        r.SetLocator(&l)?;
        Ok(r)
    }
}

/// The devices of a category, in Windows' order.
fn devices(category: &GUID) -> Vec<IMoniker> {
    let mut out = Vec::new();
    let Ok(all) = create::<ICreateDevEnum>(&CLSID_SystemDeviceEnum) else { return out };
    let mut list: Option<IEnumMoniker> = None;
    // SAFETY: see the module's note. An empty category leaves `list` empty.
    unsafe {
        let _ = all.CreateClassEnumerator(category, &mut list, 0);
        let Some(list) = list else { return out };
        while out.len() < 64 {
            let mut one = [None];
            if list.Next(&mut one, None) != HRESULT(0) {
                break;
            }
            out.extend(one.into_iter().flatten());
        }
    }
    out
}

/// What people call a device.
fn friendly_name(m: &IMoniker) -> String {
    // SAFETY: see the module's note.
    unsafe {
        let Ok(bag) = m.BindToStorage::<_, _, IPropertyBag>(None, None) else { return String::new() };
        let mut v = VARIANT::default();
        if bag.Read(w!("FriendlyName"), &mut v, None).is_err() {
            return String::new();
        }
        BSTR::try_from(&v).map(|b| b.display().to_string()).unwrap_or_default()
    }
}

/// The name Windows finds a device by, the same after a restart.
fn full_name(m: &IMoniker) -> String {
    // SAFETY: see the module's note. The text is ours to free, and is freed once, after it is copied.
    unsafe {
        let Ok(p) = m.GetDisplayName(None, None) else { return String::new() };
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

fn filter_of(m: &IMoniker) -> windows::core::Result<IBaseFilter> {
    // SAFETY: see the module's note.
    unsafe { m.BindToObject::<_, _, IBaseFilter>(None, None) }
}

/// A filter's pins that go one way and aren't connected yet.
fn free_pins(f: &IBaseFilter, way: PIN_DIRECTION) -> Vec<IPin> {
    let mut out = Vec::new();
    // SAFETY: see the module's note.
    unsafe {
        let Ok(all) = f.EnumPins() else { return out };
        for _ in 0..64 {
            let mut one = [None];
            if all.Next(&mut one, None) != HRESULT(0) {
                break;
            }
            out.extend(one.into_iter().flatten().filter(|p| p.QueryDirection().is_ok_and(|d| d == way) && p.ConnectedTo().is_err()));
        }
    }
    out
}

/// Joins two filters by the first of their pins that fit.
fn connect(g: &IGraphBuilder, from: &IBaseFilter, to: &IBaseFilter) -> windows::core::Result<()> {
    let mut last = windows::core::Error::from(VFW_E_CANNOT_CONNECT);
    let into = free_pins(to, PINDIR_INPUT);
    for o in free_pins(from, PINDIR_OUTPUT) {
        for i in &into {
            // SAFETY: see the module's note.
            match unsafe { g.ConnectDirect(&o, i, None) } {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
    }
    Err(last)
}

fn add(g: &IGraphBuilder, f: &IBaseFilter, name: PCWSTR) -> Tuned<()> {
    // SAFETY: see the module's note.
    unsafe { g.AddFilter(f, name) }.map_err(|e| failed("the tuner could not be opened", &e))
}

/// What a card says of its signal.
#[derive(Debug, Default, Clone, Copy)]
struct Signal {
    locked: bool,
    present: bool,
    /// 0 to 100.
    quality: i32,
    strength: i32,
}

/// The parts of a filter that can do something: measure the signal, choose the polarisation, talk to the dish.
fn parts<T: Interface>(f: &IBaseFilter) -> Vec<T> {
    let mut out = Vec::new();
    // SAFETY: see the module's note. `kinds` is as long as the call is told.
    unsafe {
        let Ok(top) = f.cast::<IBDA_Topology>() else { return out };
        let (mut n, mut kinds) = (0_u32, [0_u32; 32]);
        if top.GetNodeTypes(&mut n, &mut kinds).is_err() {
            return out;
        }
        for k in kinds.iter().take(n as usize) {
            let mut node: Option<IUnknown> = None;
            // Pins 0 and 1 are the ends of the path through a tuner, by convention.
            if top.GetControlNode(0, 1, *k, &mut node).is_ok()
                && let Some(s) = node.and_then(|n| n.cast::<T>().ok())
            {
                out.push(s);
            }
        }
    }
    out
}

fn measure(all: &[IBDA_SignalStatistics]) -> Signal {
    let mut s = Signal::default();
    for m in all {
        let (mut locked, mut present, mut quality, mut strength) = (0_u8, 0_u8, 0_i32, 0_i32);
        // SAFETY: see the module's note. A card leaves alone what it doesn't measure.
        unsafe {
            let _ = m.SignalLocked(&mut locked);
            let _ = m.SignalPresent(&mut present);
            let _ = m.SignalQuality(&mut quality);
            let _ = m.SignalStrength(&mut strength);
        }
        s.locked |= locked != 0;
        s.present |= present != 0;
        s.quality = s.quality.max(quality);
        if strength != 0 {
            s.strength = strength;
        }
    }
    s
}

/// The dish as a card's Windows driver lets us reach it.
struct Wire {
    /// Microsoft's own way to send DiSEqC, where the driver has it.
    commands: IBDA_DiseqCommand,
    polarity: Option<IBDA_FrequencyFilter>,
    changes: Option<IBDA_DeviceControl>,
    /// The voltage the last tune request asked for.
    high: bool,
    sent: u32,
}

impl Wire {
    fn of(card: &IBaseFilter, high: bool) -> crate::error::Result<Wire> {
        let Some(commands) = parts::<IBDA_DiseqCommand>(card).into_iter().next() else {
            return Err(Error::msg(
                "this card's Windows driver has no standard way to send dish switch commands (DiSEqC), so the dish can't be switched with it. A newer driver may have it; without a switch, on one satellite, the card can still be used",
            ));
        };
        let w = Wire { commands, polarity: parts(card).into_iter().next(), changes: card.cast().ok(), high, sent: 0 };
        // Drivers differ in which of these they know, and work without.
        // SAFETY: see the module's note.
        let _ = w.change(|| unsafe { w.commands.SetEnableDiseqCommands(1) });
        // SAFETY: see the module's note.
        let _ = w.change(|| unsafe { w.commands.SetDiseqRepeats(0) });
        Ok(w)
    }

    /// Makes one change the way BDA wants them: opened, made, committed.
    fn change(&self, make: impl Fn() -> windows::core::Result<()>) -> windows::core::Result<()> {
        // SAFETY: see the module's note.
        let opened = self.changes.as_ref().is_some_and(|c| unsafe { c.StartChanges() }.is_ok());
        let made = make();
        if opened && let Some(c) = &self.changes {
            // SAFETY: see the module's note. Every opened change is committed, a failed one too, or the next can't open.
            let committed = unsafe { c.CommitChanges() };
            made.and(committed)
        } else {
            made
        }
    }

    /// Has the driver choose an input itself, for those that don't take whole messages.
    fn source(&self, input: u32, burst: bool) -> windows::core::Result<()> {
        // SAFETY: see the module's note.
        self.change(|| unsafe {
            self.commands.SetDiseqUseToneBurst(u8::from(burst))?;
            self.commands.SetDiseqLNBSource(input)
        })
    }
}

fn refused(what: &str, e: &windows::core::Error) -> Error {
    Error::msg(format!("this card's Windows driver refused {what} ({:#010x}), so the dish can't be switched with it", e.code().0))
}

impl Gear for Wire {
    /// The driver turns the tone off for a message, and on again with the band.
    fn tone(&mut self, _on: bool) -> crate::error::Result<()> {
        Ok(())
    }

    /// The voltage goes with the polarisation: horizontal is 18 V.
    fn high_voltage(&mut self, high: bool) -> crate::error::Result<()> {
        if high == self.high {
            return Ok(());
        }
        let Some(p) = &self.polarity else {
            return Err(Error::msg(
                "this card's Windows driver can't change the dish's voltage by itself, which one cable for several receivers needs",
            ));
        };
        let way = if high { BDA_POLARISATION_LINEAR_H } else { BDA_POLARISATION_LINEAR_V };
        // SAFETY: see the module's note.
        self.change(|| unsafe { p.SetPolarity(way) }).map_err(|e| refused("to change the dish's voltage", &e))?;
        self.high = high;
        Ok(())
    }

    fn send(&mut self, message: &[u8]) -> crate::error::Result<()> {
        self.sent += 1;
        // SAFETY: see the module's note. The driver copies the message.
        let Err(e) = self.change(|| unsafe { self.commands.put_DiseqSendCommand(self.sent, message) }) else { return Ok(()) };
        // A 1.0 switch's input can also be chosen by its number.
        if let [_, 0x10, 0x38, data] = message
            && self.source(u32::from((data >> 2) & 3), false).is_ok()
        {
            return Ok(());
        }
        Err(refused("a dish switch command (DiSEqC)", &e))
    }

    /// After a message the burst is an extra, and asking for it here would choose an input again.
    fn burst(&mut self, b: bool) -> crate::error::Result<()> {
        if self.sent > 0 { Ok(()) } else { self.source(u32::from(b), true).map_err(|e| refused("a tone burst", &e)) }
    }
}

/// A built graph. Dropping it stops the card.
struct Graph {
    control: IMediaControl,
    events: IMediaEvent,
    provider: ITuner,
    grabber: ISampleGrabber,
    space: ITuningSpace,
    kind: Space,
    card: IBaseFilter,
    meters: Vec<IBDA_SignalStatistics>,
}

impl Drop for Graph {
    fn drop(&mut self) {
        // SAFETY: see the module's note. Stop returns once no more samples can come.
        unsafe {
            let _ = self.control.Stop();
            let _ = self.grabber.SetCallback(std::ptr::null_mut(), 1);
        }
    }
}

/// Builds a graph for the card that suits the broadcast, runs it, and waits for a signal.
fn tune(ask: &Ask, stop: &Receiver<()>, flow: &Arc<Flow>) -> Tuned<(Graph, Tuning)> {
    let first = ask.tries.first().ok_or_else(|| Error::msg("bad tuning"))?;
    let mut last: TuneError = Error::msg("unknown broadcast system").into();
    for kind in spaces(&first.system) {
        match build(ask, *kind, first, flow) {
            Ok(g) => {
                let t = g.lock(ask, stop, flow)?;
                return Ok((g, t));
            }
            Err(TuneError::Other(Error::Busy)) => return Err(Error::Busy.into()),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn build(ask: &Ask, kind: Space, first: &Tuning, flow: &Arc<Flow>) -> Tuned<Graph> {
    let set = |e: windows::core::Error| failed("Windows' tuner support refused the tuning", &e);
    let g: IGraphBuilder = create(&CLSID_FilterGraph).map_err(set)?;

    let tuning = space(kind, &first.system, ask.lnb).map_err(set)?;
    let own = match (kind, first.system.as_str()) {
        (Space::Satellite, _) => CLSID_DVBSNetworkProvider,
        (Space::Dvb, "dvbc") => CLSID_DVBCNetworkProvider,
        (Space::Dvb, _) => CLSID_DVBTNetworkProvider,
        _ => CLSID_ATSCNetworkProvider,
    };
    let provider: IBaseFilter = create(&CLSID_NetworkProvider).or_else(|_| create(&own)).map_err(set)?;
    let head: ITuner = provider.cast().map_err(set)?;
    // SAFETY: see the module's note.
    unsafe {
        head.SetTuningSpace(&tuning).map_err(set)?;
        head.SetTuneRequest(&request(&tuning, kind, first).map_err(set)?).map_err(set)?;
    }
    add(&g, &provider, w!("Network provider"))?;

    let card = devices(&KSCATEGORY_BDA_NETWORK_TUNER)
        .into_iter()
        .find(|m| ask.device.is_empty() || full_name(m) == ask.device || friendly_name(m) == ask.device)
        .ok_or_else(|| Error::msg("that tuner isn't connected to this machine"))?;
    let card = filter_of(&card).map_err(|e| failed("the tuner could not be opened", &e))?;
    add(&g, &card, w!("Tuner"))?;
    connect(&g, &provider, &card).map_err(|e| failed("this tuner can't receive that broadcast system", &e))?;

    // Most cards have a second filter that brings the stream into the computer.
    let mut receiver = None;
    for m in devices(&KSCATEGORY_BDA_RECEIVER_COMPONENT) {
        let Ok(f) = filter_of(&m) else { continue };
        if add(&g, &f, w!("Receiver")).is_err() {
            continue;
        }
        if connect(&g, &card, &f).is_ok() {
            receiver = Some(f);
            break;
        }
        // SAFETY: see the module's note.
        let _ = unsafe { g.RemoveFilter(&f) };
    }

    let tap: IBaseFilter = create(&CLSID_SAMPLE_GRABBER).map_err(set)?;
    let grabber: ISampleGrabber = tap.cast().map_err(set)?;
    let sink: ISampleGrabberCB = Sink(flow.clone()).into();
    let any = AM_MEDIA_TYPE { majortype: MEDIATYPE_Stream, ..Default::default() };
    // SAFETY: see the module's note. The grabber copies the type, and counts the callback for itself.
    unsafe {
        grabber.SetMediaType(&any).ok().map_err(set)?;
        grabber.SetOneShot(false.into()).ok().map_err(set)?;
        grabber.SetBufferSamples(false.into()).ok().map_err(set)?;
        grabber.SetCallback(sink.as_raw(), 1).ok().map_err(set)?;
    }
    add(&g, &tap, w!("Stream"))?;
    connect(&g, receiver.as_ref().unwrap_or(&card), &tap).map_err(|e| failed("the tuner gives no transport stream", &e))?;

    // The provider hears what is broadcast through the demultiplexer and the information filter on it.
    // Some cards tune without, so a machine that lacks them still gets a try.
    let demux = create::<IBaseFilter>(&CLSID_MPEG2Demultiplexer)
        .ok()
        .filter(|d| add(&g, d, w!("Demultiplexer")).is_ok() && connect(&g, &tap, d).is_ok());
    match demux {
        Some(d) => {
            let joined = devices(&KSCATEGORY_BDA_TRANSPORT_INFORMATION)
                .iter()
                .any(|m| filter_of(m).is_ok_and(|f| add(&g, &f, w!("Transport information")).is_ok() && connect(&g, &d, &f).is_ok()));
            if !joined {
                tracing::debug!(topic = "tuner", "Windows' transport information filter could not be used");
            }
        }
        None => {
            let end: IBaseFilter = create(&CLSID_NULL_RENDERER).map_err(set)?;
            add(&g, &end, w!("End"))?;
            connect(&g, &tap, &end).map_err(set)?;
        }
    }

    let mut all = parts(&card);
    all.extend(receiver.iter().flat_map(parts::<IBDA_SignalStatistics>));
    Ok(Graph {
        control: g.cast().map_err(set)?,
        events: g.cast().map_err(set)?,
        provider: head,
        grabber,
        space: tuning,
        kind,
        card,
        meters: all,
    })
}

impl Graph {
    /// Asks the card for a tuning.
    fn ask(&self, t: &Tuning) -> windows::core::Result<()> {
        let r = request(&self.space, self.kind, t)?;
        // SAFETY: see the module's note.
        unsafe { self.provider.SetTuneRequest(&r) }
    }

    /// Tells the dish something while the card is tuned to `t`.
    fn speak(&self, t: &Tuning, steps: &[Step]) -> Tuned<()> {
        Ok(dish::tell(steps, &mut Wire::of(&self.card, t.pol == "h")?)?)
    }

    /// Runs the card and tries each tuning until one has a signal.
    fn lock(&self, ask: &Ask, stop: &Receiver<()>, flow: &Flow) -> Tuned<Tuning> {
        // SAFETY: see the module's note.
        unsafe { self.control.Run() }.map_err(|e| failed("the tuner could not be started", &e))?;
        let mut best = Signal::default();
        let steps = ask.feed.as_ref().map_or(&[][..], |f| &f.steps);
        let again = ask.feed.as_ref().map_or(&[][..], |f| &f.again);
        if let Some(first) = ask.tries.first().filter(|_| !steps.is_empty()) {
            // The first request gives the dish its power; the switch is told, and the loop below asks again.
            self.ask(first).map_err(|e| failed("Windows' tuner support refused the tuning", &e))?;
            self.speak(first, steps)?;
            if let Some(aim) = ask.feed.as_ref().and_then(|f| f.aim.as_ref())
                && !matches!(stop.recv_timeout(dish::turning(&format!("bda{}", ask.device), aim)), Err(RecvTimeoutError::Timeout))
            {
                return Err(Error::msg("stopped").into());
            }
        }
        for t in &ask.tries {
            let asked = self.ask(t);
            if let Err(e) = asked {
                tracing::debug!(topic = "tuner", modulation = t.modulation, why = %e, "the tuner refused a tuning");
                continue;
            }
            let (from, end) = (flow.seen.load(Relaxed), Instant::now() + ask.wait);
            let mut repeat = (!again.is_empty()).then(|| Instant::now() + dish::patience());
            while Instant::now() < end {
                match stop.recv_timeout(Duration::from_millis(100)) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => return Err(Error::msg("stopped").into()), // nobody waits for it any more
                }
                let s = measure(&self.meters);
                // A card that measures nothing has a signal when packets come.
                if s.locked || (self.meters.is_empty() && flow.seen.load(Relaxed) > from + 188 * 64) {
                    tracing::debug!(topic = "tuner", quality = s.quality, strength = s.strength, modulation = t.modulation, "signal");
                    flow.live.store(true, Relaxed);
                    return Ok(t.clone());
                }
                if repeat.is_some_and(|r| Instant::now() >= r) {
                    repeat = None;
                    self.speak(t, again)?;
                }
                best.present |= s.present;
                best.quality = best.quality.max(s.quality);
            }
        }
        Err(TuneError::NoLock(match best {
            Signal { quality, .. } if quality > 0 => format!("signal quality {quality}%"),
            Signal { present: true, .. } => "something is there, but it can't be read".into(),
            _ => String::new(),
        }))
    }

    /// Waits until the stream is dropped or the card is gone.
    fn watch(&self, stop: &Receiver<()>, flow: &Flow) {
        while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(Duration::from_secs(1)) {
            let (mut code, mut a, mut b) = (0_i32, 0_isize, 0_isize);
            // SAFETY: see the module's note. What an event carries is freed once, after it is read.
            while unsafe { self.events.GetEvent(&mut code, &mut a, &mut b, 0) }.is_ok() {
                // SAFETY: as above.
                let _ = unsafe { self.events.FreeEventParams(code, a, b) };
                let lost = code == EC_DEVICE_LOST as i32 && b == 0;
                if lost || code == EC_ERRORABORT as i32 || code == EC_ERRORABORTEX as i32 {
                    let _ = flow.tx.send(Err(std::io::Error::other("the tuner stopped, or was unplugged")));
                    return;
                }
            }
        }
    }
}

/// The broadcast systems a card's demodulators are for: the setting, and the name people know.
fn systems(f: &IBaseFilter) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    // SAFETY: see the module's note. `nodes` is as long as the call is told.
    unsafe {
        let Ok(top) = f.cast::<IBDA_Topology>() else { return out };
        let (mut n, mut nodes) = (0_u32, [BDANODE_DESCRIPTOR::default(); 32]);
        if top.GetNodeDescriptors(&mut n, &mut nodes).is_err() {
            return out;
        }
        let has = |g: GUID| {
            nodes.iter().take(n as usize).any(|d| {
                let function = d.guidFunction; // the struct is packed
                function == g
            })
        };
        let vsb = has(KSNODE_BDA_8VSB_DEMODULATOR);
        if vsb {
            out.push(("atsc", "ATSC"));
        }
        if has(KSNODE_BDA_COFDM_DEMODULATOR) {
            out.push(("dvbt", "DVB-T"));
        }
        if has(KSNODE_BDA_8PSK_DEMODULATOR) {
            out.push(("dvbs2", "DVB-S2"));
        } else if has(KSNODE_BDA_QPSK_DEMODULATOR) {
            out.push(("dvbs", "DVB-S"));
        }
        if has(KSNODE_BDA_QAM_DEMODULATOR) {
            out.push(if vsb { ("qam-us", "cable") } else { ("dvbc", "DVB-C") });
        }
    }
    out
}

/// Whether a satellite card's driver says it can't send dish commands. One that says nothing isn't judged.
fn mute(f: &IBaseFilter) -> bool {
    // SAFETY: see the module's note. `kinds` and `can` are as long as the calls are told.
    unsafe {
        let Ok(top) = f.cast::<IBDA_Topology>() else { return false };
        let (mut n, mut kinds) = (0_u32, [0_u32; 32]);
        if top.GetNodeTypes(&mut n, &mut kinds).is_err() {
            return false;
        }
        let mut told = false;
        for k in kinds.iter().take(n as usize) {
            let (mut n, mut can) = (0_u32, [GUID::zeroed(); 32]);
            if top.GetNodeInterfaces(*k, &mut n, &mut can).is_ok() {
                told |= n > 0;
                if can.iter().take(n as usize).any(|g| *g == IBDA_DiseqCommand::IID) {
                    return false;
                }
            }
        }
        told
    }
}

/// Lists the digital tuners Windows knows.
pub(super) async fn discover() -> Vec<Found> {
    let (say, heard) = oneshot::channel();
    // A thread of its own: a driver that hangs then holds up nothing but this answer.
    let started = std::thread::Builder::new().name("tuner search".into()).spawn(move || {
        let Ok(_com) = Com::start() else { return };
        let mut out = Vec::new();
        for m in devices(&KSCATEGORY_BDA_NETWORK_TUNER) {
            let filter = filter_of(&m).ok();
            let known = filter.as_ref().map(systems).unwrap_or_default();
            let satellite = known.iter().any(|s| matches!(s.0, "dvbs" | "dvbs2"));
            let mut detail = known.iter().map(|s| s.1).collect::<Vec<_>>().join(", ");
            if satellite && filter.as_ref().is_some_and(mute) {
                detail.push_str(" (its Windows driver can't switch between satellites: no DiSEqC)");
            }
            let name = friendly_name(&m);
            let mut f = Found {
                driver: "bda".into(),
                name: if name.is_empty() { "Digital tuner".into() } else { name },
                detail,
                options: [("device".to_string(), full_name(&m))].into(),
            };
            if let Some((system, _)) = known.first() {
                f.options.insert("system".into(), (*system).into());
            }
            out.push(f);
        }
        let _ = say.send(out);
    });
    if started.is_err() {
        return Vec::new();
    }
    tokio::time::timeout(Duration::from_secs(10), heard).await.ok().and_then(Result::ok).unwrap_or_default()
}
