use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

fn main() {
    // Worker #5242, 2026-12-30: three diagnostic repeats sample the OS contract,
    // not the later loaded acceptance proof. The timeout matches nobody_listens.
    for attempt in 1..=3 {
        let zero = "127.0.0.1:0".parse().unwrap();
        let result = TcpStream::connect_timeout(&zero, Duration::from_secs(3));
        println!(
            "{} attempt {attempt}: port zero connect {:?}",
            std::env::consts::OS,
            result.as_ref().map(|_| ()).map_err(|error| error.kind())
        );
    }

    for attempt in 1..=3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = TcpStream::connect(address).unwrap();
        let (held, _) = listener.accept().unwrap();
        socket2::SockRef::from(&held)
            .set_reuse_address(false)
            .unwrap();
        drop(listener);
        let refusal = TcpStream::connect_timeout(&address, Duration::from_secs(3))
            .unwrap_err()
            .kind();
        let competing = TcpListener::bind(address);
        println!(
            "{} attempt {attempt}: established-port refusal {refusal:?}, competing bind {:?}",
            std::env::consts::OS,
            competing.as_ref().map(|_| ()).map_err(|error| error.kind())
        );
        assert_eq!(refusal, ErrorKind::ConnectionRefused);
        assert_eq!(competing.unwrap_err().kind(), ErrorKind::AddrInUse);
        drop((held, peer));
    }
}
