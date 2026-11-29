use std::{io, net::SocketAddr, ops::RangeInclusive, time::Instant};

pub(super) fn connect<T>(
    addresses: &[SocketAddr],
    source_ports: RangeInclusive<u16>,
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut dial: impl FnMut(SocketAddr, u16, Instant) -> io::Result<T>,
) -> io::Result<T> {
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no server addresses available");
    for (index, &address) in addresses.iter().enumerate() {
        let started = now();
        if started >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Leave time for other resolved addresses if this one does not answer.
        let left = u32::try_from(addresses.len() - index).unwrap_or(u32::MAX);
        let address_deadline = started + (deadline - started) / left;
        for port in source_ports.clone() {
            if now() >= address_deadline {
                last_error = io::ErrorKind::TimedOut.into();
                break;
            }
            match dial(address, port, address_deadline) {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    let kind = error.kind();
                    last_error =
                        io::Error::new(kind, format!("{address} from port {port}: {error}"));
                    // A local bind or TCP tuple collision can be resolved by
                    // another source port. A remote failure needs another address.
                    if kind != io::ErrorKind::AddrInUse {
                        break;
                    }
                }
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, time::Duration};

    const BUDGET: Duration = Duration::from_secs(10);

    #[test]
    fn local_port_conflict_retries_but_refused_peer_advances_to_next_address() {
        let first = SocketAddr::from(([127, 0, 0, 1], 1));
        let second = SocketAddr::from(([127, 0, 0, 2], 1));
        let start = Instant::now();
        let mut attempts = Vec::new();
        let result = connect(
            &[first, second],
            10..=13,
            start + BUDGET,
            || start,
            |addr, port, _| {
                attempts.push((addr, port));
                match (addr, port) {
                    (_, 10) if addr == first => Err(io::ErrorKind::AddrInUse.into()),
                    (_, _) if addr == first => Err(io::ErrorKind::ConnectionRefused.into()),
                    _ => Ok(()),
                }
            },
        );
        assert!(result.is_ok());
        assert_eq!(attempts, [(first, 10), (first, 11), (second, 10)]);
    }

    #[test]
    fn timed_out_addresses_share_one_deadline_and_each_receive_one_attempt() {
        let first = SocketAddr::from(([127, 0, 0, 1], 1));
        let second = SocketAddr::from(([127, 0, 0, 2], 1));
        let start = Instant::now();
        let clock = Cell::new(start);
        let mut attempts = Vec::new();
        let result = connect(
            &[first, second],
            10..=13,
            start + BUDGET,
            || clock.get(),
            |addr, port, until| {
                attempts.push((addr, port, until - start));
                clock.set(until);
                Err::<(), _>(io::ErrorKind::TimedOut.into())
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(attempts, [(first, 10, BUDGET / 2), (second, 10, BUDGET)]);
    }

    #[test]
    fn port_conflicts_do_not_restart_the_timeout() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 1));
        let start = Instant::now();
        let clock = Cell::new(start);
        let mut attempts = 0;
        let result = connect(
            &[addr],
            10..=13,
            start + BUDGET,
            || clock.get(),
            |_, _, until| {
                attempts += 1;
                clock.set(until);
                Err::<(), _>(io::ErrorKind::AddrInUse.into())
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(attempts, 1);
    }
}
