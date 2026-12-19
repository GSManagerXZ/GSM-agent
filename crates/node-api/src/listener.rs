use std::{
    io,
    net::{SocketAddr, SocketAddrV4, TcpListener},
};

use socket2::{Domain, Protocol, Socket, Type};

/// 绑定 TCP 监听。IPv6 未指定地址显式启用双栈，其余地址保留所选地址族。
pub fn bind_tcp_listener(address: SocketAddr) -> io::Result<TcpListener> {
    let address = match address {
        SocketAddr::V6(address) => address
            .ip()
            .to_ipv4_mapped()
            .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, address.port())))
            .unwrap_or(SocketAddr::V6(address)),
        address => address,
    };
    #[cfg(windows)]
    reject_existing_ipv4_listener(address)?;
    let domain = if address.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    #[cfg(windows)]
    set_exclusive_address_use(&socket)?;
    if address.is_ipv6() {
        socket.set_only_v6(!address.ip().is_unspecified())?;
    }
    socket.bind(&address.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

#[cfg(windows)]
fn reject_existing_ipv4_listener(address: SocketAddr) -> io::Result<()> {
    use std::{
        io::ErrorKind,
        net::{Ipv4Addr, SocketAddrV4, TcpStream},
        time::Duration,
    };

    if address.port() == 0 || (!address.is_ipv4() && !address.ip().is_unspecified()) {
        return Ok(());
    }
    let ip = if address.is_ipv4() && !address.ip().is_unspecified() {
        match address.ip() {
            std::net::IpAddr::V4(ip) => ip,
            _ => unreachable!(),
        }
    } else {
        Ipv4Addr::LOCALHOST
    };
    let target = SocketAddrV4::new(ip, address.port());
    // Windows 空闲回环端口可能约 2 秒才返回连接被拒绝，超时不能当作空闲。
    match TcpStream::connect_timeout(&target.into(), Duration::from_millis(3500)) {
        Ok(_) => Err(io::Error::new(
            ErrorKind::AddrInUse,
            format!("IPv4 地址 {target} 已有 TCP 监听，请释放端口或更换端口后重试"),
        )),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => Ok(()),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("无法确认 IPv4 地址 {target} 的监听状态：{error}，请检查本机网络后重试"),
        )),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)] // WinSock 独占绑定防止 IPv4 与双栈 IPv6 对同一端口并存。
fn set_exclusive_address_use(socket: &Socket) -> io::Result<()> {
    use std::{mem::size_of, os::windows::io::AsRawSocket};
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, setsockopt,
    };

    let enabled: i32 = 1;
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&enabled as *const i32).cast(),
            size_of::<i32>() as i32,
        )
    };
    if result == SOCKET_ERROR {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};

    #[cfg(windows)]
    #[test]
    fn released_ipv4_port_can_be_bound_again_but_not_shared() {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let listener = bind_tcp_listener(address).unwrap();
        assert_eq!(listener.local_addr().unwrap(), address);
        assert_eq!(
            bind_tcp_listener(address).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
    }

    #[cfg(windows)]
    #[test]
    fn released_dual_stack_port_can_be_bound_again() {
        let address = bind_tcp_listener("[::]:0".parse().unwrap())
            .unwrap()
            .local_addr()
            .unwrap();
        let listener = bind_tcp_listener(address).unwrap();
        assert_eq!(listener.local_addr().unwrap(), address);
        TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, address.port())).unwrap();
    }

    #[test]
    fn ipv6_wildcard_is_dual_stack_and_existing_binding_conflicts() {
        let listener = bind_tcp_listener("[::]:0".parse().unwrap()).unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, address.port()))
            .expect("IPv4 loopback should connect to the dual-stack wildcard listener");
        let (accepted, _) = listener.accept().unwrap();
        drop((client, accepted));
        assert!(bind_tcp_listener(address).is_err());
    }

    #[test]
    fn dual_stack_wildcard_rejects_a_standard_ipv4_listener() {
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = v4.local_addr().unwrap().port();
        assert!(bind_tcp_listener(format!("[::]:{port}").parse().unwrap()).is_err());
    }

    #[test]
    fn standard_ipv4_listener_cannot_reuse_a_dual_stack_port() {
        let v6 = bind_tcp_listener("[::]:0".parse().unwrap()).unwrap();
        let port = v6.local_addr().unwrap().port();
        assert!(std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_ipv4_binding_when_an_ordinary_dual_stack_v6_listener_is_present() {
        let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
        socket.set_only_v6(false).unwrap();
        socket
            .bind(&"[::]:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        socket.listen(16).unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        assert_eq!(
            bind_tcp_listener(address.into()).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
    }

    #[test]
    fn ipv4_loopback_and_ipv6_loopback_may_share_a_port() {
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = v4.local_addr().unwrap().port();
        let v6 = bind_tcp_listener(format!("[::1]:{port}").parse().unwrap()).unwrap();
        assert!(v6.local_addr().unwrap().is_ipv6());
    }

    #[test]
    fn explicit_address_families_are_preserved() {
        let v4 = bind_tcp_listener("127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(v4.local_addr().unwrap().is_ipv4());
        let v6 = bind_tcp_listener("[::1]:0".parse().unwrap()).unwrap();
        assert!(v6.local_addr().unwrap().is_ipv6());
    }
}
