//! Tiny root helper executed via KernelSU `su` to open an Apple USB device
//! node (`/dev/bus/usb/BBB/DDD`), switch to its usbmux configuration, claim the
//! usbmux interface, and pass the open file descriptor back to the Android app
//! over an abstract Unix domain socket using `SCM_RIGHTS`.
//!
//! Usage: ksu-usb-helper <abstract_socket_name> <usbfs_path> [serial]

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::ffi::{CString, c_int, c_uint, c_void};
    use std::io;
    use std::mem::{self, size_of};
    use std::ptr;

    const IOC_NONE: u32 = 0;
    const IOC_WRITE: u32 = 1;
    const IOC_READ: u32 = 2;

    const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
        (dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr
    }

    #[repr(C)]
    struct UsbDevFsCtrlTransfer {
        b_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        w_length: u16,
        timeout: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct UsbDevFsIoctl {
        ifno: c_int,
        ioctl_code: c_int,
        data: *mut c_void,
    }

    const USBDEVFS_CONTROL: u32 = ioc(IOC_READ | IOC_WRITE, 0, size_of::<UsbDevFsCtrlTransfer>());
    const USBDEVFS_SETCONFIGURATION: u32 = ioc(IOC_READ, 5, size_of::<c_uint>());
    const USBDEVFS_CLAIMINTERFACE: u32 = ioc(IOC_READ, 15, size_of::<c_uint>());
    const USBDEVFS_IOCTL: u32 = ioc(IOC_READ | IOC_WRITE, 18, size_of::<UsbDevFsIoctl>());
    const USBDEVFS_DISCONNECT: u32 = ioc(IOC_NONE, 22, 0);

    const VENDOR_APPLE: u16 = 0x05ac;
    const MUX_CLASS: u8 = 0xff;
    const MUX_SUBCLASS: u8 = 0xfe;
    const MUX_PROTOCOL: u8 = 0x02;

    #[derive(Debug)]
    struct MuxInfo {
        product_id: u16,
        config_value: u8,
        interface_number: u8,
        ep_in: u8,
        ep_out: u8,
        max_packet_out: u16,
    }

    fn json_escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out
    }

    fn is_mux_pid(pid: u16) -> bool {
        (0x1290..=0x12af).contains(&pid) || (0x1901..=0x1905).contains(&pid)
    }

    fn parse_mux_descriptor(raw: &[u8]) -> Result<MuxInfo, String> {
        if raw.len() < 18 || raw[1] != 0x01 {
            return Err("Invalid USB device descriptor".into());
        }
        let vendor = u16::from_le_bytes([raw[8], raw[9]]);
        let product_id = u16::from_le_bytes([raw[10], raw[11]]);
        if vendor != VENDOR_APPLE || !is_mux_pid(product_id) {
            return Err(format!(
                "Not a supported Apple usbmux device ({vendor:04x}:{product_id:04x})"
            ));
        }

        let mut offset = raw[0] as usize;
        let mut current_config: u8 = 0;
        let mut current_iface: Option<u8> = None;
        let mut in_mux_iface = false;
        let mut ep_in: Option<u8> = None;
        let mut ep_out: Option<u8> = None;
        let mut max_packet_out: u16 = 512;

        while offset + 2 <= raw.len() {
            let len = raw[offset] as usize;
            let dtype = raw[offset + 1];
            if len < 2 || offset + len > raw.len() {
                break;
            }
            match dtype {
                0x02 if len >= 6 => {
                    // Configuration descriptor
                    current_config = raw[offset + 5];
                    current_iface = None;
                    in_mux_iface = false;
                    ep_in = None;
                    ep_out = None;
                }
                0x04 if len >= 9 => {
                    // Interface descriptor
                    let ifnum = raw[offset + 2];
                    let cls = raw[offset + 5];
                    let sub = raw[offset + 6];
                    let proto = raw[offset + 7];
                    current_iface = Some(ifnum);
                    in_mux_iface = cls == MUX_CLASS && sub == MUX_SUBCLASS && proto == MUX_PROTOCOL;
                    if in_mux_iface {
                        ep_in = None;
                        ep_out = None;
                    }
                }
                0x05 if len >= 6 && in_mux_iface => {
                    // Endpoint descriptor
                    let addr = raw[offset + 2];
                    let attrs = raw[offset + 3];
                    let mps = u16::from_le_bytes([raw[offset + 4], raw[offset + 5]]) & 0x07ff;
                    if (attrs & 0x03) == 0x02 {
                        if (addr & 0x80) != 0 {
                            ep_in = Some(addr);
                        } else {
                            ep_out = Some(addr);
                            if mps > 0 {
                                max_packet_out = mps;
                            }
                        }
                    }
                    if let (Some(iface), Some(ein), Some(eout)) = (current_iface, ep_in, ep_out) {
                        return Ok(MuxInfo {
                            product_id,
                            config_value: current_config,
                            interface_number: iface,
                            ep_in: ein,
                            ep_out: eout,
                            max_packet_out,
                        });
                    }
                }
                _ => {}
            }
            offset += len;
        }

        Err("Apple usbmux interface (ff/fe/02) not found in USB descriptors".into())
    }

    fn connect_abstract(name: &str) -> Result<c_int, String> {
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() >= 107 {
            return Err("Invalid abstract socket name length".into());
        }
        let sock = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if sock < 0 {
            return Err(format!("socket() failed: {}", io::Error::last_os_error()));
        }
        let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        addr.sun_path[0] = 0;
        for (i, &b) in name_bytes.iter().enumerate() {
            addr.sun_path[1 + i] = b as libc::c_char;
        }
        let addr_len = (size_of::<libc::sa_family_t>() + 1 + name_bytes.len()) as libc::socklen_t;
        let rc = unsafe {
            libc::connect(
                sock,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(sock) };
            return Err(format!("connect(@{name}) failed: {err}"));
        }
        Ok(sock)
    }

    fn send_with_optional_fd(sock: c_int, payload: &[u8], fd_to_send: Option<c_int>) -> Result<(), String> {
        let mut iov = libc::iovec {
            iov_base: payload.as_ptr() as *mut c_void,
            iov_len: payload.len(),
        };
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;

        let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<c_int>() as u32) as usize };
        let mut ctrl_buf = vec![0u8; cmsg_space];

        if let Some(usb_fd) = fd_to_send {
            msg.msg_control = ctrl_buf.as_mut_ptr() as *mut c_void;
            msg.msg_controllen = ctrl_buf.len() as _;
            let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
            if cmsg.is_null() {
                return Err("CMSG_FIRSTHDR returned null".into());
            }
            unsafe {
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<c_int>() as u32) as _;
                ptr::copy_nonoverlapping(
                    &usb_fd as *const c_int as *const u8,
                    libc::CMSG_DATA(cmsg),
                    size_of::<c_int>(),
                );
            }
        }

        let sent = unsafe { libc::sendmsg(sock, &msg, 0) };
        if sent < 0 {
            return Err(format!("sendmsg() failed: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    fn send_error(sock: c_int, message: &str) {
        let payload = format!("{{\"ok\":false,\"error\":\"{}\"}}\n", json_escape(message));
        let _ = send_with_optional_fd(sock, payload.as_bytes(), None);
    }

    fn open_and_configure(usbfs_path: &str) -> Result<(c_int, MuxInfo), String> {
        let cpath = CString::new(usbfs_path).map_err(|_| "Invalid usbfs path".to_string())?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "open({usbfs_path}) failed: {}",
                io::Error::last_os_error()
            ));
        }

        let mut buf = vec![0u8; 4096];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n <= 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(format!("read descriptors failed: {err}"));
        }
        buf.truncate(n as usize);

        let mux = match parse_mux_descriptor(&buf) {
            Ok(m) => m,
            Err(e) => {
                unsafe { libc::close(fd) };
                return Err(e);
            }
        };

        // Check active USB configuration via GET_CONFIGURATION control transfer.
        let mut active_cfg: u8 = 0;
        let mut ctrl = UsbDevFsCtrlTransfer {
            b_request_type: 0x80, // DIR_IN | STANDARD | DEVICE
            b_request: 0x08,      // GET_CONFIGURATION
            w_value: 0,
            w_index: 0,
            w_length: 1,
            timeout: 1000,
            data: &mut active_cfg as *mut u8 as *mut c_void,
        };
        let get_rc = unsafe { libc::ioctl(fd, USBDEVFS_CONTROL as _, &mut ctrl) };
        let need_set = get_rc != 1 || active_cfg != mux.config_value;
        if need_set && mux.config_value > 0 {
            let cfg_val: c_uint = mux.config_value as c_uint;
            let rc = unsafe { libc::ioctl(fd, USBDEVFS_SETCONFIGURATION as _, &cfg_val) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::close(fd) };
                return Err(format!(
                    "USBDEVFS_SETCONFIGURATION({}) failed: {err}",
                    mux.config_value
                ));
            }
        }

        // Detach any kernel driver holding the usbmux interface (ignore errors like ENODATA).
        let mut disc = UsbDevFsIoctl {
            ifno: mux.interface_number as c_int,
            ioctl_code: USBDEVFS_DISCONNECT as c_int,
            data: ptr::null_mut(),
        };
        unsafe {
            libc::ioctl(fd, USBDEVFS_IOCTL as _, &mut disc);
        }

        // Claim the Apple usbmux interface.
        let iface: c_uint = mux.interface_number as c_uint;
        let claim_rc = unsafe { libc::ioctl(fd, USBDEVFS_CLAIMINTERFACE as _, &iface) };
        if claim_rc < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(format!(
                "USBDEVFS_CLAIMINTERFACE({}) failed: {err}",
                mux.interface_number
            ));
        }

        Ok((fd, mux))
    }

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().collect();
        if args.len() < 3 {
            eprintln!("Usage: ksu-usb-helper <abstract_socket_name> <usbfs_path> [serial]");
            return 2;
        }
        let socket_name = &args[1];
        let usbfs_path = &args[2];
        let serial = args.get(3).map(String::as_str).unwrap_or("");

        let sock = match connect_abstract(socket_name) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };

        let result = match open_and_configure(usbfs_path) {
            Ok((usb_fd, mux)) => {
                let payload = format!(
                    "{{\"ok\":true,\"productId\":{},\"config\":{},\"interface\":{},\"epIn\":{},\"epOut\":{},\"maxPacketOut\":{},\"serial\":\"{}\"}}\n",
                    mux.product_id,
                    mux.config_value,
                    mux.interface_number,
                    mux.ep_in,
                    mux.ep_out,
                    mux.max_packet_out,
                    json_escape(serial)
                );
                let send_res = send_with_optional_fd(sock, payload.as_bytes(), Some(usb_fd));
                unsafe { libc::close(usb_fd) };
                send_res
            }
            Err(e) => {
                send_error(sock, &e);
                Err(e)
            }
        };

        unsafe { libc::close(sock) };
        match result {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        }
    }
}

fn main() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    std::process::exit(imp::run());
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        eprintln!("ksu-usb-helper only runs on Linux/Android");
        std::process::exit(1);
    }
}
