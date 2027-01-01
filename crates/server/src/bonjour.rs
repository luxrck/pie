//! iOS uses Bonjour for local discovery without raw multicast privileges.
//! The instance carries only the public rendezvous number and a listening address.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    net::SocketAddr,
    os::fd::AsRawFd,
    ptr::{null, null_mut},
};
use tokio::io::unix::AsyncFd;

type Ref = *mut c_void;
type Text = *const c_char;
const KIND: &CStr = c"_pie-pair._tcp";

unsafe extern "C" {
    fn DNSServiceRegister(
        handle: *mut Ref,
        flags: u32,
        interface: u32,
        name: Text,
        kind: Text,
        domain: Text,
        host: Text,
        port: u16,
        length: u16,
        txt: *const c_void,
        callback: Option<extern "C" fn(Ref, u32, i32, Text, Text, Text, Ref)>,
        context: Ref,
    ) -> i32;
    fn DNSServiceBrowse(
        handle: *mut Ref,
        flags: u32,
        interface: u32,
        kind: Text,
        domain: Text,
        callback: unsafe extern "C" fn(Ref, u32, u32, i32, Text, Text, Text, Ref),
        context: Ref,
    ) -> i32;
    fn DNSServiceRefSockFD(handle: Ref) -> i32;
    fn DNSServiceProcessResult(handle: Ref) -> i32;
    fn DNSServiceRefDeallocate(handle: Ref);
}

pub(super) struct Service(Ref);
// SAFETY: each handle has one owner. Only that task drives callbacks and teardown.
unsafe impl Send for Service {}
impl Drop for Service {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) }
    }
}
impl AsRawFd for Service {
    fn as_raw_fd(&self) -> i32 {
        unsafe { DNSServiceRefSockFD(self.0) }
    }
}

pub(super) fn advertise(room: &str, addr: SocketAddr, interface: u32) -> Option<Service> {
    let name = CString::new(format!("{room} {addr}")).ok()?;
    let mut handle = null_mut();
    let status = unsafe {
        DNSServiceRegister(
            &mut handle,
            0,
            interface,
            name.as_ptr(),
            KIND.as_ptr(),
            c"local.".as_ptr(),
            null(),
            addr.port().to_be(),
            0,
            null(),
            None,
            null_mut(),
        )
    };
    (status == 0).then(|| Service(handle))
}

pub(super) async fn browse(interface: u32) -> Option<(SocketAddr, String)> {
    type Found = Option<(SocketAddr, String)>;
    unsafe extern "C" fn found(
        _: Ref,
        flags: u32,
        _: u32,
        error: i32,
        name: Text,
        _: Text,
        _: Text,
        context: Ref,
    ) {
        if error != 0 || flags & 2 == 0 || name.is_null() {
            return;
        }
        let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
            return;
        };
        let Some((room, addr)) = name.split_once(' ') else {
            return;
        };
        if room.len() == 6
            && room.bytes().all(|b| b.is_ascii_digit())
            && let Ok(addr) = addr.parse::<SocketAddr>()
            && addr.port() != 0
            && !addr.ip().is_unspecified()
            && !addr.ip().is_multicast()
        {
            // Only invoked synchronously from ProcessResult below, before the box drops.
            unsafe { *context.cast::<Found>() = Some((addr, room.to_owned())) };
        }
    }
    let mut result: Box<Found> = Box::new(None);
    let mut service = {
        let mut handle = null_mut();
        let status = unsafe {
            DNSServiceBrowse(
                &mut handle,
                0,
                interface,
                KIND.as_ptr(),
                c"local.".as_ptr(),
                found,
                (&raw mut *result).cast(),
            )
        };
        if status != 0 {
            return None;
        }
        // The socket belongs to this handle and stays open until Service drops.
        unsafe { AsyncFd::register(Service(handle)) }.ok()?
    };
    loop {
        let mut ready = service.readable_mut().await.ok()?;
        ready.clear_ready();
        drop(ready);
        if unsafe { DNSServiceProcessResult(service.get_ref().0) } != 0 {
            return None;
        }
        if result.is_some() {
            return result.take();
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn local_pairing_service() {
    // kDNSServiceInterfaceIndexLocalOnly never advertises on the network.
    let addr = "127.0.0.1:43021".parse().unwrap();
    let _service = advertise("073165", addr, u32::MAX).unwrap();
    let found = tokio::time::timeout(std::time::Duration::from_secs(4), browse(u32::MAX)).await;
    assert_eq!(found.unwrap(), Some((addr, "073165".into())));
}
