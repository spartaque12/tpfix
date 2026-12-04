//! Precision-touchpad HID report parsing via per-usage HidP_* calls (no caps structs).

use crate::engine::{Contact, Frame, MAX_CONTACTS};
use std::ptr::null_mut;
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidP_GetUsageValue, HidP_GetUsages, HidP_Input, HIDP_STATUS_SUCCESS,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::UI::Input::{
    GetRawInputDeviceInfoW, RIDI_DEVICEINFO, RIDI_PREPARSEDDATA, RID_DEVICE_INFO, RIM_TYPEHID,
};

const PAGE_DIGITIZER: u16 = 0x0D;
const PAGE_GENERIC: u16 = 0x01;
const U_X: u16 = 0x30;
const U_Y: u16 = 0x31;
const U_TIP: u16 = 0x42;
const U_CONF: u16 = 0x47;
const U_WIDTH: u16 = 0x48;
const U_HEIGHT: u16 = 0x49;
const U_CONTACT_ID: u16 = 0x51;
const U_CONTACT_COUNT: u16 = 0x54;
const U_SCAN_TIME: u16 = 0x56;
const PAGE_BUTTON: u16 = 0x09;

pub const CIRQUE_VID: u32 = 0x0488;
pub const CIRQUE_PID: u32 = 0x104B;

pub struct Device {
    /// u64-backed so the preparsed blob is suitably aligned for hid.dll.
    preparsed: Vec<u64>,
    pub vid: u32,
    pub pid: u32,
    pub accepted: bool,
    pub probed: bool,
    pub max_link: u16,
    pub has_scan: bool,
    pub has_id: bool,
    pub has_size: bool,
}

impl Device {
    fn pp(&self) -> isize {
        self.preparsed.as_ptr() as isize
    }

    pub fn open(h: HANDLE, any_device: bool) -> Option<Device> {
        unsafe {
            let mut size = 0u32;
            GetRawInputDeviceInfoW(h, RIDI_PREPARSEDDATA, null_mut(), &mut size);
            if size == 0 {
                return None;
            }
            let mut pp = vec![0u64; (size as usize).div_ceil(8)];
            if GetRawInputDeviceInfoW(h, RIDI_PREPARSEDDATA, pp.as_mut_ptr().cast(), &mut size) == u32::MAX {
                return None;
            }

            let mut info: RID_DEVICE_INFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
            let mut isz = info.cbSize;
            GetRawInputDeviceInfoW(h, RIDI_DEVICEINFO, (&mut info as *mut RID_DEVICE_INFO).cast(), &mut isz);
            let (vid, pid) = if info.dwType == RIM_TYPEHID {
                (info.Anonymous.hid.dwVendorId, info.Anonymous.hid.dwProductId)
            } else {
                (0, 0)
            };
            Some(Device {
                preparsed: pp,
                vid,
                pid,
                accepted: any_device || (vid == CIRQUE_VID && pid == CIRQUE_PID),
                probed: false,
                max_link: 5,
                has_scan: false,
                has_id: false,
                has_size: false,
            })
        }
    }

    fn value(&self, page: u16, link: u16, usage: u16, rep: &[u8]) -> Option<u32> {
        let mut v = 0u32;
        let st = unsafe {
            HidP_GetUsageValue(HidP_Input, page, link, usage, &mut v, self.pp(), rep.as_ptr(), rep.len() as u32)
        };
        (st == HIDP_STATUS_SUCCESS).then_some(v)
    }

    /// Returns (tip, confidence) for one finger link collection.
    fn buttons(&self, link: u16, rep: &mut [u8]) -> (bool, bool) {
        let mut list = [0u16; 16];
        let mut len = list.len() as u32;
        let st = unsafe {
            HidP_GetUsages(
                HidP_Input,
                PAGE_DIGITIZER,
                link,
                list.as_mut_ptr(),
                &mut len,
                self.pp(),
                rep.as_mut_ptr(),
                rep.len() as u32,
            )
        };
        if st != HIDP_STATUS_SUCCESS {
            return (false, false);
        }
        let used = &list[..(len as usize).min(list.len())];
        (used.contains(&U_TIP), used.contains(&U_CONF))
    }

    /// Physical clickpad button (button page, top-level collection).
    fn button(&self, rep: &mut [u8]) -> bool {
        let mut list = [0u16; 8];
        let mut len = list.len() as u32;
        let st = unsafe {
            HidP_GetUsages(
                HidP_Input,
                PAGE_BUTTON,
                0,
                list.as_mut_ptr(),
                &mut len,
                self.pp(),
                rep.as_mut_ptr(),
                rep.len() as u32,
            )
        };
        st == HIDP_STATUS_SUCCESS && len > 0
    }

    /// One-time discovery of the report layout, from the first report.
    pub fn probe(&mut self, rep: &[u8]) {
        self.probed = true;
        let mut max = 0;
        for link in 1..=10u16 {
            if self.value(PAGE_GENERIC, link, U_X, rep).is_some() {
                max = link;
            }
        }
        self.max_link = if max == 0 { 5 } else { max };
        self.has_scan = self.value(PAGE_DIGITIZER, 0, U_SCAN_TIME, rep).is_some();
        self.has_id = self.value(PAGE_DIGITIZER, 1, U_CONTACT_ID, rep).is_some();
        self.has_size = self.value(PAGE_DIGITIZER, 1, U_WIDTH, rep).is_some()
            && self.value(PAGE_DIGITIZER, 1, U_HEIGHT, rep).is_some();
    }

    pub fn parse(&self, rep: &mut [u8]) -> Frame {
        let count = self.value(PAGE_DIGITIZER, 0, U_CONTACT_COUNT, rep).unwrap_or(0);
        let scan_time = if self.has_scan { self.value(PAGE_DIGITIZER, 0, U_SCAN_TIME, rep) } else { None };
        let mut tips = [Contact::default(); MAX_CONTACTS];
        let mut n_tips = 0u8;
        for link in 1..=self.max_link {
            let Some(x) = self.value(PAGE_GENERIC, link, U_X, rep) else { continue };
            let (tip, conf) = self.buttons(link, rep);
            if !tip {
                continue;
            }
            if (n_tips as usize) < MAX_CONTACTS {
                let y = self.value(PAGE_GENERIC, link, U_Y, rep).unwrap_or(0);
                tips[n_tips as usize] = Contact {
                    id: if self.has_id { self.value(PAGE_DIGITIZER, link, U_CONTACT_ID, rep) } else { None },
                    tip,
                    conf,
                    x: x as i32,
                    y: y as i32,
                    w: if self.has_size { self.value(PAGE_DIGITIZER, link, U_WIDTH, rep) } else { None },
                    h: if self.has_size { self.value(PAGE_DIGITIZER, link, U_HEIGHT, rep) } else { None },
                };
            }
            n_tips = n_tips.saturating_add(1);
        }
        let lone = (n_tips > 0).then(|| tips[0]);
        let button = self.button(rep);
        Frame { count, scan_time, lone, n_tips, tips, button }
    }
}
