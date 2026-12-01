//! Which CPU takes each device's interrupts.
//!
//! The kernel sends every interrupt of the VM's devices to CPU 0 unless told otherwise, and the
//! guest runs nothing that tells it. So one CPU handles the network, the disks, the Mac's
//! folders and the socket device all connections between the Mac and the guest go through, and
//! when that CPU falls behind, or the Mac doesn't run it for a while, every one of them waits.
//! Under load that was tens of seconds in which no connection could be opened. Spread out, a
//! busy disk or network no longer holds up the connections, and the socket device has a CPU of
//! its own.

/// The virtio device ID of the VM's socket device.
const SOCKET_DEVICE: u32 = 0x13;

/// The interrupt number of each virtio device in `/proc/interrupts`, by device name (`virtio8`).
#[must_use]
pub fn virtio(interrupts: &str) -> Vec<(u32, String)> {
    interrupts
        .lines()
        .filter_map(|line| {
            let (number, rest) = line.split_once(':')?;
            let number = number.trim().parse().ok()?;
            let name = rest.split_whitespace().last()?;
            name.starts_with("virtio").then(|| (number, name.to_owned()))
        })
        .collect()
}

/// The CPU for each interrupt, given each one's virtio device ID and the number of CPUs: the
/// socket device gets the last CPU to itself, and the others take turns on the rest, from the
/// next-to-last down.
#[must_use]
pub fn spread(devices: &[(u32, u32)], cpus: usize) -> Vec<(u32, usize)> {
    if cpus < 2 {
        return devices.iter().map(|&(interrupt, _)| (interrupt, 0)).collect();
    }
    let own = cpus - 1;
    let mut others = (0..own).rev().cycle();
    devices
        .iter()
        .map(|&(interrupt, device)| {
            let cpu = if device == SOCKET_DEVICE { own } else { others.next().unwrap_or(0) };
            (interrupt, cpu)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERRUPTS: &str = "           CPU0       CPU1
 11:      30689      38850    GICv3  27 Level     arch_timer
 13:        347          0    GICv3  65 Level     virtio0
 21:      13642          0    GICv3  76 Level     virtio8
 24:          0          0    GICv3  36 Level     rtc-pl031
IPI0:       171        446       Rescheduling interrupts
";

    #[test]
    fn finds_each_virtio_devices_interrupt() {
        assert_eq!(virtio(INTERRUPTS), [(13, "virtio0".to_owned()), (21, "virtio8".to_owned())]);
    }

    #[test]
    fn the_socket_device_has_the_last_cpu_to_itself() {
        let devices = [(13, 0x1a), (14, 0x03), (21, SOCKET_DEVICE), (22, 0x01), (23, 0x02)];
        let spread = spread(&devices, 4);
        assert_eq!(spread, [(13, 2), (14, 1), (21, 3), (22, 0), (23, 2)]);
    }

    #[test]
    fn with_two_cpus_everything_else_shares_the_first() {
        let spread = spread(&[(13, 0x01), (21, SOCKET_DEVICE), (23, 0x02)], 2);
        assert_eq!(spread, [(13, 0), (21, 1), (23, 0)]);
    }

    #[test]
    fn with_one_cpu_everything_stays_on_it() {
        assert_eq!(spread(&[(13, 0x01), (21, SOCKET_DEVICE)], 1), [(13, 0), (21, 0)]);
    }
}
