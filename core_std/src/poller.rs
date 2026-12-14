use bitflags::bitflags;
use std::io;
use vm_core::{
    Args, CallInfo, Errors, HandleSlice, Heap, HostCtx, KetteTools, Map, MapInit, MapKind, Object,
    Result as VmResult, SetupError, SlotFlags, Smi, VM, Value, VmError, bail,
};

#[repr(i64)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PollOp {
    Add = 1,
    Del = 2,
    Mod = 3,
}

impl PollOp {
    pub fn from_i64(value: i64) -> Option<Self> {
        match value {
            1 => Some(Self::Add),
            2 => Some(Self::Del),
            3 => Some(Self::Mod),
            _ => None,
        }
    }
}

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct PollEvents: i64 {
        const READABLE = 1 << 0;
        const WRITABLE = 1 << 1;
        const ERROR = 1 << 2;
        const HUP = 1 << 3;
    }
}

pub fn install(vm: &mut VM) -> Result<(), SetupError> {
    let methods = vm.register_methods([
        ("create", poller_create, 0),
        ("ctl", poller_ctl, 5),
        ("wait", poller_wait, 3),
        ("wake", poller_wake, 2),
        ("close", poller_close, 2),
        ("setNonBlocking", poller_set_nonblocking, 1),
    ]);

    let mut thread = vm.attach();
    thread.handle_scope(|vm, heap, _, scope| {
        let primitives = KetteTools::primitives(heap, vm.interner(), &scope)
            .expect("KetteTools primitives are installed before the poller");
        let prototype = heap
            .known()
            .object_prototype
            .get_handle(heap, &scope)
            .erase();
        let map = heap.allocate_handle::<Map>(
            MapInit::object(MapKind::OBJECT.union(MapKind::EXTENDABLE), &[], prototype),
            &scope,
        );
        let namespace = scope.handle(heap.new_object(&scope, map, HandleSlice::EMPTY));
        Object::install_methods(vm, heap, &scope, namespace, &methods);

        let constants = [
            ("add", PollOp::Add as i64),
            ("del", PollOp::Del as i64),
            ("mod", PollOp::Mod as i64),
            ("readable", PollEvents::READABLE.bits()),
            ("writable", PollEvents::WRITABLE.bits()),
            ("error", PollEvents::ERROR.bits()),
            ("hup", PollEvents::HUP.bits()),
        ];
        for (name, value) in constants {
            let value = scope.handle(Smi::new(value).into_value());
            Object::install_data(vm, heap, &scope, namespace, name, value, SlotFlags::DATA);
        }

        Object::install_data(
            vm,
            heap,
            &scope,
            primitives,
            "poller",
            namespace.erase(),
            SlotFlags::DATA,
        );
    });
    Ok(())
}

fn os_error<'h>(ctx: HostCtx<'h>, error: io::Error) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    Err(Errors::throw_with(
        heap,
        state,
        VmError::OsError,
        &error.to_string(),
    ))
}

fn number(heap: &Heap, args: Args, index: usize) -> Option<i64> {
    args.get(heap, index).to_i64()
}

/// `poller.create()` -> `[fd, wake]`
fn poller_create<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    match imp::create() {
        Ok((fd, wake)) => {
            let HostCtx { heap, state, .. } = ctx;
            Ok(state.handle_scope(|scope| {
                let values = scope.stage(&[
                    Smi::new(fd as i64).into_value(),
                    Smi::new(wake as i64).into_value(),
                ]);
                heap.new_array(&scope, values).erase()
            }))
        }
        Err(error) => os_error(ctx, error),
    }
}

/// `poller.ctl(fd, op, target, events, id)` -> status
fn poller_ctl<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects an fd"
        );
    };
    let Some(op) = number(heap, args, 1) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects an op"
        );
    };
    let Some(target) = number(heap, args, 2) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects a target fd"
        );
    };
    let events = PollEvents::from_bits_truncate(number(heap, args, 3).unwrap_or(0));
    let id = number(heap, args, 4).unwrap_or(0);
    let status = match PollOp::from_i64(op) {
        Some(op) => imp::ctl(fd as i32, op, target as i32, events, id as u64)
            .unwrap_or_else(|error| error.raw_os_error().unwrap_or(-1)),
        None => 0,
    };
    Ok(Smi::new(status as i64).into_value())
}

/// `poller.wait(fd, wake, timeoutMs)` -> `[id, mask, ...]`
fn poller_wait<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let fd = number(ctx.heap, args, 0);
    let wake = number(ctx.heap, args, 1).unwrap_or(-1);
    let timeout = number(ctx.heap, args, 2).unwrap_or(-1);
    let Some(fd) = fd else {
        bail!(
            ctx.heap,
            ctx.state,
            VmError::InvalidOperandType,
            "poller.wait expects an fd"
        );
    };
    let events = ctx
        .heap
        .enter_syscall(|| imp::wait(fd as i32, wake as i32, timeout));
    match events {
        Ok(events) => {
            let HostCtx { heap, state, .. } = ctx;
            Ok(state.handle_scope(|scope| {
                let mut values = Vec::with_capacity(events.len() * 2);
                for (id, mask) in events {
                    values.push(Smi::new(id as i64).into_value());
                    values.push(Smi::new(mask.bits()).into_value());
                }
                let values = scope.stage(&values);
                heap.new_array(&scope, values).erase()
            }))
        }
        Err(error) => os_error(ctx, error),
    }
}

/// `poller.wake(fd, wake)` -> nil
fn poller_wake<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.wake expects an fd"
        );
    };
    let wake = number(heap, args, 1).unwrap_or(-1);
    let _ = imp::wake(fd as i32, wake as i32);
    Ok(heap.known().undefined.get(heap).erase())
}

/// `poller.close(fd, wake)` -> nil
fn poller_close<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, .. } = ctx;
    let fd = number(heap, args, 0).unwrap_or(-1) as i32;
    let wake = number(heap, args, 1).unwrap_or(-1) as i32;
    imp::close(fd, wake);
    Ok(heap.known().undefined.get(heap).erase())
}

/// `poller.setNonBlocking(fd)` -> nil
fn poller_set_nonblocking<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "setNonBlocking expects an fd"
        );
    };
    #[cfg(unix)]
    unsafe {
        let flags = libc::fcntl(fd as i32, libc::F_GETFL);
        if flags < 0 {
            let error = io::Error::last_os_error();
            bail!(heap, state, VmError::OsError, &error.to_string());
        }
        if libc::fcntl(fd as i32, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            let error = io::Error::last_os_error();
            bail!(heap, state, VmError::OsError, &error.to_string());
        }
    }
    #[cfg(not(unix))]
    {
        bail!(
            heap,
            state,
            VmError::OsError,
            "setNonBlocking is not implemented"
        );
    }
    Ok(heap.known().undefined.get(heap).erase())
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{PollEvents, PollOp};
    use std::io;

    pub fn create() -> io::Result<(i32, i32)> {
        unsafe {
            let epfd = libc::epoll_create1(libc::EPOLL_CLOEXEC);
            if epfd < 0 {
                return Err(io::Error::last_os_error());
            }
            let wake = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if wake < 0 {
                let error = io::Error::last_os_error();
                libc::close(epfd);
                return Err(error);
            }
            let mut event = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: 0,
            };
            if libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wake, &mut event) < 0 {
                let error = io::Error::last_os_error();
                libc::close(wake);
                libc::close(epfd);
                return Err(error);
            }
            Ok((epfd, wake))
        }
    }

    fn mask(events: PollEvents) -> u32 {
        let mut mask = 0;
        if events.contains(PollEvents::READABLE) {
            mask |= libc::EPOLLIN | libc::EPOLLRDHUP;
        }
        if events.contains(PollEvents::WRITABLE) {
            mask |= libc::EPOLLOUT;
        }
        if events.contains(PollEvents::ERROR) {
            mask |= libc::EPOLLERR;
        }
        if events.contains(PollEvents::HUP) {
            mask |= libc::EPOLLHUP;
        }
        mask as u32
    }

    fn arm(fd: i32, op: i32, target: i32, events: PollEvents, id: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: mask(events) | libc::EPOLLET as u32,
            u64: id,
        };
        if unsafe { libc::epoll_ctl(fd, op, target, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn ctl(fd: i32, op: PollOp, target: i32, events: PollEvents, id: u64) -> io::Result<i32> {
        match op {
            PollOp::Add => {
                if let Err(error) = arm(fd, libc::EPOLL_CTL_ADD, target, events, id) {
                    if error.raw_os_error() == Some(libc::EEXIST) {
                        arm(fd, libc::EPOLL_CTL_MOD, target, events, id)?;
                    } else {
                        return Err(error);
                    }
                }
            }
            PollOp::Mod => {
                if let Err(error) = arm(fd, libc::EPOLL_CTL_MOD, target, events, id) {
                    if error.raw_os_error() == Some(libc::ENOENT) {
                        arm(fd, libc::EPOLL_CTL_ADD, target, events, id)?;
                    } else {
                        return Err(error);
                    }
                }
            }
            PollOp::Del => {
                let status = unsafe {
                    libc::epoll_ctl(fd, libc::EPOLL_CTL_DEL, target, std::ptr::null_mut())
                };
                if status < 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ENOENT) {
                        return Err(error);
                    }
                }
            }
        }
        Ok(0)
    }

    pub fn wait(fd: i32, wake: i32, timeout: i64) -> io::Result<Vec<(u64, PollEvents)>> {
        let mut buffer: [libc::epoll_event; 128] = unsafe { std::mem::zeroed() };
        let timeout = if timeout < 0 {
            -1
        } else {
            timeout.min(i32::MAX as i64) as i32
        };
        let count =
            unsafe { libc::epoll_wait(fd, buffer.as_mut_ptr(), buffer.len() as i32, timeout) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                return Ok(Vec::new());
            }
            return Err(error);
        }
        let mut events = Vec::with_capacity(count as usize);
        for event in buffer.iter().take(count as usize) {
            if event.u64 == 0 {
                let mut value = 0u64;
                unsafe {
                    libc::read(
                        wake,
                        &mut value as *mut u64 as *mut libc::c_void,
                        std::mem::size_of::<u64>(),
                    );
                }
                continue;
            }
            let mut result = PollEvents::empty();
            let flags = event.events as i32;
            if flags & (libc::EPOLLIN | libc::EPOLLRDHUP) != 0 {
                result |= PollEvents::READABLE;
            }
            if flags & libc::EPOLLOUT != 0 {
                result |= PollEvents::WRITABLE;
            }
            if flags & libc::EPOLLERR != 0 {
                result |= PollEvents::ERROR | PollEvents::READABLE | PollEvents::WRITABLE;
            }
            if flags & libc::EPOLLHUP != 0 {
                result |= PollEvents::HUP | PollEvents::READABLE | PollEvents::WRITABLE;
            }
            events.push((event.u64, result));
        }
        Ok(events)
    }

    pub fn wake(_fd: i32, wake: i32) -> io::Result<()> {
        let one: u64 = 1;
        let written = unsafe {
            libc::write(
                wake,
                &one as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            )
        };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EAGAIN) {
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn close(fd: i32, wake: i32) {
        unsafe {
            if wake >= 0 {
                libc::close(wake);
            }
            if fd >= 0 {
                libc::close(fd);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{PollEvents, PollOp};
    use std::io;

    const USER_IDENT: usize = 1;

    pub fn create() -> io::Result<(i32, i32)> {
        unsafe {
            let kq = libc::kqueue();
            if kq < 0 {
                return Err(io::Error::last_os_error());
            }
            let event = libc::kevent {
                ident: USER_IDENT,
                filter: libc::EVFILT_USER,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if libc::kevent(kq, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
                let error = io::Error::last_os_error();
                libc::close(kq);
                return Err(error);
            }
            Ok((kq, 0))
        }
    }

    fn change(target: i32, filter: i16, id: u64, flags: u16) -> libc::kevent {
        libc::kevent {
            ident: target as usize,
            filter,
            flags,
            fflags: 0,
            data: 0,
            udata: id as usize as *mut libc::c_void,
        }
    }

    pub fn ctl(fd: i32, op: PollOp, target: i32, events: PollEvents, id: u64) -> io::Result<i32> {
        let mut changes = Vec::with_capacity(2);
        match op {
            PollOp::Add | PollOp::Mod => {
                let flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR;
                if events.contains(PollEvents::READABLE) {
                    changes.push(change(target, libc::EVFILT_READ, id, flags));
                }
                if events.contains(PollEvents::WRITABLE) {
                    changes.push(change(target, libc::EVFILT_WRITE, id, flags));
                }
            }
            PollOp::Del => {
                let flags = libc::EV_DELETE;
                changes.push(change(target, libc::EVFILT_READ, id, flags));
                changes.push(change(target, libc::EVFILT_WRITE, id, flags));
            }
        }
        for change in &changes {
            let status =
                unsafe { libc::kevent(fd, change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if status < 0 {
                let error = io::Error::last_os_error();
                if op != PollOp::Del || error.raw_os_error() != Some(libc::ENOENT) {
                    return Err(error);
                }
            }
        }
        Ok(0)
    }

    pub fn wait(fd: i32, _wake: i32, timeout: i64) -> io::Result<Vec<(u64, PollEvents)>> {
        let mut buffer: [libc::kevent; 128] = unsafe { std::mem::zeroed() };
        let timespec = if timeout < 0 {
            None
        } else {
            Some(libc::timespec {
                tv_sec: timeout / 1000,
                tv_nsec: (timeout % 1000) * 1_000_000,
            })
        };
        let timeout_ptr = timespec
            .as_ref()
            .map_or(std::ptr::null(), |value| value as *const libc::timespec);
        let count = unsafe {
            libc::kevent(
                fd,
                std::ptr::null(),
                0,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
                timeout_ptr,
            )
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                return Ok(Vec::new());
            }
            return Err(error);
        }
        let mut events = Vec::with_capacity(count as usize);
        for event in buffer.iter().take(count as usize) {
            if event.filter == libc::EVFILT_USER {
                continue;
            }
            let id = event.udata as usize as u64;
            let mut result = PollEvents::empty();
            if event.filter == libc::EVFILT_READ {
                result |= PollEvents::READABLE;
            }
            if event.filter == libc::EVFILT_WRITE {
                result |= PollEvents::WRITABLE;
            }
            if event.flags & libc::EV_EOF != 0 {
                result |= PollEvents::HUP | PollEvents::READABLE | PollEvents::WRITABLE;
            }
            if event.flags & libc::EV_ERROR != 0 {
                result |= PollEvents::ERROR | PollEvents::READABLE | PollEvents::WRITABLE;
            }
            events.push((id, result));
        }
        Ok(events)
    }

    pub fn wake(fd: i32, _wake: i32) -> io::Result<()> {
        let event = libc::kevent {
            ident: USER_IDENT,
            filter: libc::EVFILT_USER,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: libc::NOTE_TRIGGER,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        unsafe {
            if libc::kevent(fd, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub fn close(fd: i32, _wake: i32) {
        unsafe {
            if fd >= 0 {
                libc::close(fd);
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{PollEvents, PollOp};
    use std::io;

    pub fn create() -> io::Result<(i32, i32)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "poller is not implemented",
        ))
    }

    pub fn ctl(
        _fd: i32,
        _op: PollOp,
        _target: i32,
        _events: PollEvents,
        _id: u64,
    ) -> io::Result<i32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "poller is not implemented",
        ))
    }

    pub fn wait(_fd: i32, _wake: i32, _timeout: i64) -> io::Result<Vec<(u64, PollEvents)>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "poller is not implemented",
        ))
    }

    pub fn wake(_fd: i32, _wake: i32) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "poller is not implemented",
        ))
    }

    pub fn close(_fd: i32, _wake: i32) {}
}
