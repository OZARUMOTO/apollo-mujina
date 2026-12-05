//! macOS-specific USB platform support.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use core_foundation::base::{CFType, TCFType, kCFAllocatorDefault};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use io_kit_sys::{
    IOIteratorNext, IOObjectRelease, IORegistryEntryCreateCFProperty,
    IORegistryEntrySearchCFProperty, IOServiceGetMatchingServices, IOServiceMatching,
    kIOMasterPortDefault, kIORegistryIterateParents, kIORegistryIterateRecursively,
    ret::kIOReturnSuccess,
    types::{io_iterator_t, io_object_t},
};
use nusb::DeviceInfo;
use tokio::time::sleep;

use crate::tracing::prelude::*;

/// Encode the IOKit location ID as a device path string.
pub fn device_path(device: &DeviceInfo) -> String {
    format!("IOKit:0x{:08x}", device.location_id())
}

/// Search for serial ports associated with a USB device by IOKit
/// location ID.
///
/// Searches for IOSerialBSDClient entries whose parent USB device
/// has a matching location ID. Returns /dev/cu.* callout device
/// paths, sorted for consistent ordering.
///
/// The IOKit scan runs on a blocking thread to avoid stalling the
/// Tokio runtime.
///
/// Retries until at least `expected` ports appear, since macOS
/// has the same race as Linux where the USB device is visible
/// before the CDC ACM driver has published the IOSerialBSDClient
/// nub and the /dev/cu.* node exists. Unlike Linux, permissions
/// are not a concern since macOS creates device nodes with final
/// permissions.
pub async fn get_serial_ports(device_path: &str, expected: usize) -> Result<Vec<String>> {
    const RETRIES: u32 = 20;
    const DELAY: Duration = Duration::from_millis(100);

    let path = device_path.to_string();
    let mut found = 0;

    for attempt in 0..RETRIES {
        let p = path.clone();
        let ports = tokio::task::spawn_blocking(move || find_serial_ports_blocking(&p)).await??;

        if ports.len() >= expected {
            return Ok(ports);
        }

        found = found.max(ports.len());

        if attempt + 1 < RETRIES {
            debug!(
                attempt = attempt + 1,
                device_path, "waiting for serial ports to become available"
            );
            sleep(DELAY).await;
        }
    }

    bail!(
        "expected {} serial ports at {}, found {} after {} retries",
        expected,
        device_path,
        found,
        RETRIES,
    );
}

/// One candidate tty node for a device, tagged with the USB interface
/// it serves so channels can be ordered and duplicate drivers collapsed.
struct PortEntry {
    /// `bInterfaceNumber` of the interface this node belongs to.
    interface: Option<i64>,
    /// Whether this node was published by macOS's built-in serial driver.
    apple_legacy: bool,
    callout: String,
}

/// Base name macOS's built-in serial driver gives its tty nodes.
const LEGACY_SLCOM_BASE_NAME: &str = "usbserial-";

fn find_serial_ports_blocking(device_path: &str) -> Result<Vec<String>> {
    let location_id = device_path
        .strip_prefix("IOKit:0x")
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .with_context(|| format!("invalid IOKit device path: {}", device_path))?;

    let mut entries: Vec<PortEntry> = Vec::new();

    // SAFETY: IOServiceMatching returns a CFMutableDictionaryRef
    // following the Create Rule.  IOServiceGetMatchingServices
    // consumes it (releases on our behalf), so we must not release
    // the dictionary ourselves.
    let matching = unsafe { IOServiceMatching(c"IOSerialBSDClient".as_ptr()) };
    if matching.is_null() {
        bail!("failed to create IOSerialBSDClient matching dictionary");
    }

    let mut iterator: io_iterator_t = 0;
    // SAFETY: matching is non-null and will be consumed by this call.
    // iterator is written to on success.
    let result =
        unsafe { IOServiceGetMatchingServices(kIOMasterPortDefault, matching, &mut iterator) };
    if result != kIOReturnSuccess {
        bail!(
            "IOServiceGetMatchingServices failed for serial: 0x{:08x}",
            result
        );
    }

    loop {
        // SAFETY: iterator is a valid io_iterator_t from a successful
        // IOServiceGetMatchingServices call above.
        let entry = unsafe { IOIteratorNext(iterator) };
        if entry == 0 {
            break;
        }

        if let Some(callout) = get_string_property(entry, "IOCalloutDevice")
            && parent_has_location_id(entry, location_id)
        {
            entries.push(PortEntry {
                interface: parent_number_property(entry, "bInterfaceNumber"),
                apple_legacy: get_string_property(entry, "IOTTYBaseName").as_deref()
                    == Some(LEGACY_SLCOM_BASE_NAME),
                callout,
            });
        }

        // SAFETY: entry is a valid io_object_t returned by
        // IOIteratorNext; we are done with it.
        unsafe { IOObjectRelease(entry) };
    }

    // SAFETY: iterator is a valid io_object_t from
    // IOServiceGetMatchingServices; we are done iterating.
    unsafe { IOObjectRelease(iterator) };

    // Order by interface number, so channel 0 is stable regardless of
    // how the bound driver named the nodes.
    entries.sort_by(|a, b| {
        a.interface
            .unwrap_or(i64::MAX)
            .cmp(&b.interface.unwrap_or(i64::MAX))
            .then_with(|| a.apple_legacy.cmp(&b.apple_legacy))
            .then_with(|| a.callout.cmp(&b.callout))
    });

    // One node per interface. A vendor dext claims the interface but
    // macOS's built-in driver leaves its own node attached to the same
    // interface, so both answer to this location ID while only one of
    // them carries data. The vendor node sorts first, so it wins.
    let mut ports = Vec::new();
    let mut previous: Option<i64> = None;
    for entry in entries {
        if let Some(interface) = entry.interface {
            if previous == Some(interface) {
                continue;
            }
            previous = Some(interface);
        }
        ports.push(entry.callout);
    }

    Ok(ports)
}

/// Read a numeric property from the nearest ancestor of an IORegistry
/// entry, searching parents recursively.
fn parent_number_property(entry: io_object_t, key: &str) -> Option<i64> {
    let cf_key = CFString::new(key);
    // SAFETY: entry is a valid io_object_t.  The returned CFTypeRef
    // follows the Create Rule (caller must release).
    let value = unsafe {
        IORegistryEntrySearchCFProperty(
            entry,
            c"IOService".as_ptr(),
            cf_key.as_concrete_TypeRef() as *const _,
            kCFAllocatorDefault,
            kIORegistryIterateParents | kIORegistryIterateRecursively,
        )
    };

    if value.is_null() {
        return None;
    }

    // SAFETY: value is a non-null CFTypeRef that we own per the
    // Create Rule; wrap_under_create_rule takes ownership.
    let cf: CFType = unsafe { TCFType::wrap_under_create_rule(value as *const _) };
    cf.downcast::<CFNumber>().and_then(|n| n.to_i64())
}

/// Check whether any parent of `entry` has the given IOKit
/// location ID.
///
/// Uses IORegistryEntrySearchCFProperty to find the nearest
/// ancestor with a locationID property. IOKit location IDs
/// encode the full hub port path, so each composite USB device
/// has a unique value and the nearest match is the right one.
fn parent_has_location_id(entry: io_object_t, target: u32) -> bool {
    let key = CFString::new("locationID");
    // SAFETY: entry is a valid io_object_t.  The "IOService" plane
    // name is a well-known constant.  The returned CFTypeRef follows
    // the Create Rule (caller must release).
    let value = unsafe {
        IORegistryEntrySearchCFProperty(
            entry,
            c"IOService".as_ptr(),
            key.as_concrete_TypeRef() as *const _,
            kCFAllocatorDefault,
            kIORegistryIterateParents | kIORegistryIterateRecursively,
        )
    };

    if value.is_null() {
        return false;
    }

    // SAFETY: value is a non-null CFTypeRef that we own per the
    // Create Rule; wrap_under_create_rule takes ownership.
    let cf: CFType = unsafe { TCFType::wrap_under_create_rule(value as *const _) };
    cf.downcast::<CFNumber>()
        .and_then(|n| n.to_i64())
        .is_some_and(|id| u32::try_from(id).ok() == Some(target))
}

/// Read a string property from an IORegistry entry.
fn get_string_property(entry: io_object_t, key: &str) -> Option<String> {
    let cf_key = CFString::new(key);
    // SAFETY: entry is a valid io_object_t.  The returned CFTypeRef
    // follows the Create Rule (caller must release).
    let value = unsafe {
        IORegistryEntryCreateCFProperty(
            entry,
            cf_key.as_concrete_TypeRef() as *const _,
            kCFAllocatorDefault,
            0,
        )
    };

    if value.is_null() {
        return None;
    }

    // SAFETY: value is a non-null CFTypeRef that we own per the
    // Create Rule; wrap_under_create_rule takes ownership.
    let cf: CFType = unsafe { TCFType::wrap_under_create_rule(value) };
    cf.downcast::<CFString>().map(|s| s.to_string())
}
