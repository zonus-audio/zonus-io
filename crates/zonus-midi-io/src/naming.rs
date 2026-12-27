//! Ids and names for ports whose system gives them neither for good: WinMM numbers its ports by
//! their place in a list that changes, and two devices of one kind have one name.

use std::collections::HashSet;

/// What the system says about a port: its name, and the path of its device where it has one.
pub(crate) struct Described {
    pub name: String,
    pub interface: Option<String>,
}

/// An id and a name for each port of one direction, both different from all the others'.
///
/// The id is the device's path, which stays the same for a device in the same socket, or the name
/// where there is no path; ports sharing one are counted. Sessions find a port by its name, so the
/// wording here is a file format: the second port of a name gets " (2)", the third " (3)".
pub(crate) fn identify(direction: &str, ports: &[Described]) -> Vec<(String, String)> {
    let own: HashSet<&str> = ports.iter().map(|p| p.name.as_str()).collect();
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    ports
        .iter()
        .map(|p| {
            let base = match &p.interface {
                Some(path) => format!("{direction}:{path}"),
                None => format!("{direction}:name:{}", p.name),
            };
            let id = first_free(&mut ids, |n| match n {
                1 => Some(base.clone()),
                n => Some(format!("{base}#{n}")),
            });
            // A device that calls itself "Keys (2)" keeps its name.
            let name = first_free(&mut names, |n| match n {
                1 => Some(p.name.clone()),
                n => Some(format!("{} ({n})", p.name)).filter(|n| !own.contains(n.as_str())),
            });
            (id, name)
        })
        .collect()
}

fn first_free(taken: &mut HashSet<String>, candidate: impl Fn(usize) -> Option<String>) -> String {
    let free = (1..)
        .filter_map(candidate)
        .find(|c| !taken.contains(c))
        .expect("a free number");
    taken.insert(free.clone());
    free
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str, interface: Option<&str>) -> Described {
        Described {
            name: name.into(),
            interface: interface.map(Into::into),
        }
    }

    #[test]
    fn ports_of_one_name_are_numbered() {
        let got = identify(
            "in",
            &[
                port("Keys", Some(r"\\?\usb#1")),
                port("Pads", None),
                port("Keys", Some(r"\\?\usb#2")),
                port("Keys", Some(r"\\?\usb#2")),
                port("Pads", None),
            ],
        );
        let want = [
            (r"in:\\?\usb#1", "Keys"),
            ("in:name:Pads", "Pads"),
            (r"in:\\?\usb#2", "Keys (2)"),
            (r"in:\\?\usb#2#2", "Keys (3)"),
            ("in:name:Pads#2", "Pads (2)"),
        ];
        let got: Vec<_> = got.iter().map(|(i, n)| (i.as_str(), n.as_str())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn a_name_that_looks_numbered_stays_with_its_device() {
        let got = identify(
            "out",
            &[
                port("Keys", None),
                port("Keys", None),
                port("Keys (2)", None),
            ],
        );
        let names: Vec<_> = got.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names[0], "Keys");
        assert_eq!(names[2], "Keys (2)");
        assert_eq!(names[1], "Keys (3)");
    }
}
