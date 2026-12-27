//! What a CoreMIDI endpoint is called in the port list and in saved sessions.
//!
//! Apple's advice for [`kMIDIPropertyName`] is to show the endpoint's name and to put the
//! device's in front where that alone would be ambiguous. Sessions find a port by its name, so
//! the exact wording is a file format: changing any rule here breaks saved projects.
//!
//! The first half of the file is those rules, on plain data; the second half asks CoreMIDI for
//! the data. An endpoint wired to external gear in Audio MIDI Setup
//! ([`kMIDIPropertyConnectionUniqueID`]) goes by the name of the gear.
//!
//! [`kMIDIPropertyName`]: https://developer.apple.com/documentation/coremidi/kmidipropertyname
//! [`kMIDIPropertyConnectionUniqueID`]: https://developer.apple.com/documentation/coremidi/kmidipropertyconnectionuniqueid

use std::ptr::{NonNull, null};

use objc2_core_foundation::{CFData, CFRetained, CFString, Type};
use objc2_core_midi::{
    MIDIDeviceGetNumberOfEntities, MIDIEndpointGetEntity, MIDIEndpointRef, MIDIEntityGetDevice,
    MIDIObjectFindByUniqueID, MIDIObjectGetDataProperty, MIDIObjectGetIntegerProperty,
    MIDIObjectGetStringProperty, MIDIObjectRef, MIDIObjectType, kMIDIPropertyConnectionUniqueID,
    kMIDIPropertyName, kMIDIPropertyUniqueID,
};

/// `OSStatus` of a call that succeeded.
const NO_ERR: i32 = 0;

// ---- The rules ---------------------------------------------------------------------------------

/// The entity an endpoint belongs to and the device around it. A missing device is an unnamed
/// one: both leave nothing to put in front.
#[derive(Default)]
struct Owner {
    entity: String,
    device: String,
    /// How many entities the device has.
    entities: u64,
}

/// The endpoint's name in the context of its device; `owner` is `None` for a virtual endpoint.
///
/// An external device with a single entity is known by the device's name alone.
fn full_name(endpoint: String, owner: Option<Owner>, external: bool) -> String {
    let Some(owner) = owner else {
        return endpoint;
    };
    let name = if endpoint.is_empty() {
        owner.entity
    } else {
        endpoint
    };
    if owner.device.is_empty() {
        name
    } else if external && owner.entities < 2 {
        owner.device
    } else if starts_with_ignoring_case(&name, &owner.device) {
        name
    } else {
        format!("{} {name}", owner.device).trim_end().to_owned()
    }
}

fn starts_with_ignoring_case(text: &str, prefix: &str) -> bool {
    // Whole strings, not character by character: the two differ for a Greek final sigma, and
    // names already saved depend on it.
    text.to_lowercase().starts_with(&prefix.to_lowercase())
}

/// The unique ids in a connection property: big-endian `SInt32`s, one after another. An
/// incomplete one at the end is ignored.
fn unpack_ids(packed: &[u8]) -> Vec<i32> {
    let (ids, _incomplete) = packed.as_chunks::<4>();
    ids.iter().copied().map(i32::from_be_bytes).collect()
}

/// The names of everything an endpoint is connected to, as one; `None` when there is no name.
fn join_names(names: impl IntoIterator<Item = String>) -> Option<String> {
    let named: Vec<_> = names.into_iter().filter(|name| !name.is_empty()).collect();
    (!named.is_empty()).then(|| named.join(", "))
}

// ---- The queries -------------------------------------------------------------------------------

/// The object's `kMIDIPropertyUniqueID`, `None` when it cannot be read.
pub(crate) fn unique_id(object: MIDIObjectRef) -> Option<i32> {
    let mut id = 0;
    let status = unsafe {
        MIDIObjectGetIntegerProperty(object, kMIDIPropertyUniqueID, NonNull::from(&mut id))
    };
    (status == NO_ERR).then_some(id)
}

/// The name an endpoint is shown and saved under: what it is connected to, else its own.
pub(crate) fn port_name(endpoint: MIDIEndpointRef) -> String {
    let connected = connections(endpoint).into_iter().filter_map(connected_name);
    join_names(connected).unwrap_or_else(|| endpoint_name(endpoint, false))
}

/// The name of the object at the far end of a connection; `None` if the id leads nowhere, as
/// when the gear has been removed from the setup.
fn connected_name(id: i32) -> Option<String> {
    let mut object = 0;
    let mut kind = MIDIObjectType::Other;
    if unsafe { MIDIObjectFindByUniqueID(id, &mut object, &mut kind) } != NO_ERR {
        return None;
    }
    Some(match kind {
        MIDIObjectType::ExternalSource | MIDIObjectType::ExternalDestination => {
            endpoint_name(object, true)
        }
        _ => own_name(object),
    })
}

fn endpoint_name(endpoint: MIDIEndpointRef, external: bool) -> String {
    full_name(own_name(endpoint), owner(endpoint), external)
}

/// `None` for a virtual endpoint: those have no entity (`MIDIEndpointGetEntity`).
fn owner(endpoint: MIDIEndpointRef) -> Option<Owner> {
    let mut entity = 0;
    let status = unsafe { MIDIEndpointGetEntity(endpoint, &mut entity) };
    if status != NO_ERR || entity == 0 {
        return None;
    }
    let mut owner = Owner {
        entity: own_name(entity),
        ..Owner::default()
    };
    let mut device = 0;
    let status = unsafe { MIDIEntityGetDevice(entity, &mut device) };
    if status == NO_ERR && device != 0 {
        owner.device = own_name(device);
        owner.entities = unsafe { MIDIDeviceGetNumberOfEntities(device) };
    }
    Some(owner)
}

/// The object's own `kMIDIPropertyName`, empty when it cannot be read.
fn own_name(object: MIDIObjectRef) -> String {
    let mut name: *const CFString = null();
    let status =
        unsafe { MIDIObjectGetStringProperty(object, kMIDIPropertyName, NonNull::from(&mut name)) };
    // SAFETY: on success CoreMIDI hands over a reference to the string.
    unsafe { take(status, name) }.map_or_else(String::new, |name| name.to_string())
}

/// The unique ids of what the object is connected to, in stored order.
fn connections(object: MIDIObjectRef) -> Vec<i32> {
    let mut packed: *const CFData = null();
    let status = unsafe {
        MIDIObjectGetDataProperty(
            object,
            kMIDIPropertyConnectionUniqueID,
            NonNull::from(&mut packed),
        )
    };
    // SAFETY: on success CoreMIDI hands over a reference to the data.
    unsafe { take(status, packed) }.map_or_else(Vec::new, |packed| unpack_ids(&packed.to_vec()))
}

/// Takes over the value a property getter returned, so that dropping it releases it.
///
/// # Safety
///
/// If `status` is success, `value` is null or a reference the caller owns.
unsafe fn take<T: Type>(status: i32, value: *const T) -> Option<CFRetained<T>> {
    let value = NonNull::new(value.cast_mut()).filter(|_| status == NO_ERR)?;
    Some(unsafe { CFRetained::from_raw(value) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(entity: &str, device: &str, entities: u64) -> Option<Owner> {
        Some(Owner {
            entity: entity.into(),
            device: device.into(),
            entities,
        })
    }

    fn internal(endpoint: &str, owner: Option<Owner>) -> String {
        full_name(endpoint.into(), owner, false)
    }

    fn external(endpoint: &str, owner: Option<Owner>) -> String {
        full_name(endpoint.into(), owner, true)
    }

    fn join(names: &[&str]) -> Option<String> {
        join_names(names.iter().map(|name| name.to_string()))
    }

    #[test]
    fn a_virtual_endpoint_goes_by_its_own_name() {
        assert_eq!(internal("Click", None), "Click");
        assert_eq!(external("Click ", None), "Click ");
        assert_eq!(internal("", None), "");
    }

    #[test]
    fn the_device_goes_in_front() {
        assert_eq!(internal("Bus 1", owner("Bus", "IAC", 1)), "IAC Bus 1");
        assert_eq!(
            external("Port 2", owner("Port", "Synth", 2)),
            "Synth Port 2"
        );
    }

    #[test]
    fn an_unnamed_endpoint_borrows_the_entitys_name() {
        assert_eq!(internal("", owner("Port A", "Box", 1)), "Box Port A");
        assert_eq!(internal("", owner("Port A", "", 1)), "Port A");
    }

    #[test]
    fn without_a_device_name_nothing_goes_in_front() {
        assert_eq!(internal("Out ", owner("Port", "", 0)), "Out ");
        assert_eq!(external("Out", owner("Port", "", 1)), "Out");
    }

    #[test]
    fn an_external_device_with_one_entity_is_its_name_alone() {
        assert_eq!(external("Port 1", owner("Port", "Synth", 1)), "Synth");
        assert_eq!(external("Port 1", owner("Port", "Synth", 0)), "Synth");
        assert_eq!(external("synth in", owner("Port", "Synth", 1)), "Synth");
        assert_eq!(
            internal("Port 1", owner("Port", "Synth", 1)),
            "Synth Port 1"
        );
    }

    #[test]
    fn the_device_is_not_named_twice() {
        assert_eq!(internal("KeyLab 61", owner("", "KeyLab", 1)), "KeyLab 61");
        assert_eq!(internal("KEYLAB in ", owner("", "KeyLab", 1)), "KEYLAB in ");
        assert_eq!(internal("ÉTUDE 1", owner("", "Étude", 1)), "ÉTUDE 1");
        assert_eq!(internal("σας 1", owner("", "ΣΑΣ", 1)), "σας 1");
        assert_eq!(internal("σασ1", owner("", "ΣΑΣ", 1)), "ΣΑΣ σασ1");
        // Only at the beginning, and only the whole of it.
        assert_eq!(internal("My Box", owner("", "Box", 1)), "Box My Box");
        assert_eq!(internal("Key", owner("", "KeyLab", 1)), "KeyLab Key");
    }

    #[test]
    fn the_prefixed_form_has_no_trailing_whitespace() {
        assert_eq!(internal("", owner("", "Box", 1)), "Box");
        assert_eq!(internal("Out \t", owner("", "Box", 1)), "Box Out");
    }

    #[test]
    fn connected_names_are_joined_in_order_without_the_empty_ones() {
        assert_eq!(join(&["B", "", "A"]).as_deref(), Some("B, A"));
        assert_eq!(join(&["Synth"]).as_deref(), Some("Synth"));
        assert_eq!(join(&["", ""]), None);
        assert_eq!(join(&[]), None);
    }

    #[test]
    fn connection_ids_are_packed_big_endian() {
        assert_eq!(
            unpack_ids(&[0, 0, 1, 2, 0xff, 0xff, 0xff, 0xfe]),
            [0x102, -2]
        );
        assert_eq!(unpack_ids(&[0, 0, 0, 7, 1, 2, 3]), [7]);
        assert!(unpack_ids(&[]).is_empty());
    }

    #[test]
    fn an_object_that_does_not_exist_has_no_id_and_no_name() {
        // CoreMIDI's property constants are null until it has been started.
        crate::platform::macos::client::Client::get().unwrap();
        assert_eq!(unique_id(0), None);
        assert_eq!(port_name(0), "");
        assert_eq!(connected_name(0), None);
    }
}
