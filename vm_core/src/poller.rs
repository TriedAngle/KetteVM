//! Native readiness poller primitives.
//!
//! The poller itself is driven from Kette: `wait` only owns the blocking
//! syscall. Registrations live in Kette so the reactor can wake guest threads
//! through the scheduler.

use crate::{
    Args, CallInfo, Errors, HandleSlice, HostCtx, KetteTools, Map, MapInit, MapKind, Object,
    PropertyDescriptor, SetupError, Smi, Tagged, VM, Value, VmError,
};
use std::io;

pub const OP_ADD: i64 = 1;
pub const OP_DEL: i64 = 2;
pub const OP_MOD: i64 = 3;

pub const READABLE: i64 = 1;
pub const WRITABLE: i64 = 2;
pub const ERROR: i64 = 4;
pub const HUP: i64 = 8;

pub fn install(vm: &mut VM) -> Result<(), SetupError> {
    let create = vm.register_native(poller_create);
    let ctl = vm.register_native(poller_ctl);
    let wait = vm.register_native(poller_wait);
    let wake = vm.register_native(poller_wake);
    let close = vm.register_native(poller_close);
    let nonblocking = vm.register_native(poller_set_nonblocking);

    let mut thread = vm.attach();
    thread.handle_scope(|thread, scope| {
        let (vm, heap, _state) = thread.split();
        let primitives = KetteTools::primitives(heap, vm.interner(), &scope)
            .expect("KetteTools primitives are installed before the poller");
        let prototype = heap
            .known()
            .object_prototype
            .get_handle(heap, &scope)
            .erase();
        let map = heap.allocate_handle::<Map>(
            MapInit {
                kind: MapKind::OBJECT.union(MapKind::EXTENDABLE),
                value_slot_count: 0,
                descriptors: &[],
                prototype,
            },
            &scope,
        );
        let namespace = scope.handle(heap.new_object(&scope, map, HandleSlice::EMPTY));

        let methods = [
            ("create", create, 0),
            ("ctl", ctl, 5),
            ("wait", wait, 3),
            ("wake", wake, 2),
            ("close", close, 2),
            ("setNonBlocking", nonblocking, 1),
        ];
        for (name, index, arity) in methods {
            Object::add_method(vm, heap, &scope, namespace, name, index, arity);
        }

        let constants = [
            ("add", OP_ADD),
            ("del", OP_DEL),
            ("mod", OP_MOD),
            ("readable", READABLE),
            ("writable", WRITABLE),
            ("error", ERROR),
            ("hup", HUP),
        ];
        for (name, value) in constants {
            let name = vm.interner().intern_str(heap, &scope, name);
            let name = scope.handle(name.as_tagged(heap));
            let value = scope.handle(Smi::new(value).into_tagged());
            Object::define_own_property_ordinary(
                heap,
                &scope,
                namespace,
                name,
                PropertyDescriptor::data(value),
            )
            .expect("install poller constant");
        }

        let name = vm.interner().intern_str(heap, &scope, "poller");
        let name = scope.handle(name.as_tagged(heap));
        Object::define_own_property_ordinary(
            heap,
            &scope,
            primitives,
            name,
            PropertyDescriptor::data(namespace.erase()),
        )
        .expect("install poller primitive");
    });
    Ok(())
}

fn os_error<'a>(ctx: HostCtx<'a>, error: io::Error) -> Tagged<'a, Value> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    Errors::raise_with(vm, heap, state, VmError::OsError, &error.to_string())
}

fn number(heap: &crate::Heap, args: Args, index: usize) -> Option<i64> {
    args.get(heap, index).to_i64()
}

/// `poller.create()` -> `[fd, wake]`
fn poller_create<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, _args: Args) -> Tagged<'a, Value> {
    match imp::create() {
        Ok((fd, wake)) => {
            let HostCtx { heap, state, .. } = ctx;
            state.handle_scope(|scope| {
                let values = scope.stage(&[
                    Smi::new(fd as i64).into_tagged(),
                    Smi::new(wake as i64).into_tagged(),
                ]);
                heap.new_array(&scope, values).erase()
            })
        }
        Err(error) => os_error(ctx, error),
    }
}

/// `poller.ctl(fd, op, target, events, id)` -> status
fn poller_ctl<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Tagged<'a, Value> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        return Errors::raise_with(
            vm,
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects an fd",
        );
    };
    let Some(op) = number(heap, args, 1) else {
        return Errors::raise_with(
            vm,
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects an op",
        );
    };
    let Some(target) = number(heap, args, 2) else {
        return Errors::raise_with(
            vm,
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects a target fd",
        );
    };
    let events = number(heap, args, 3).unwrap_or(0);
    let id = number(heap, args, 4).unwrap_or(0);
    let status = imp::ctl(fd as i32, op, target as i32, events, id as u64)
        .unwrap_or_else(|error| error.raw_os_error().unwrap_or(-1));
    Smi::new(status as i64).into_tagged()
}

/// `poller.wait(fd, wake, timeoutMs)` -> `[id, mask, ...]`
fn poller_wait<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Tagged<'a, Value> {
    let fd = number(ctx.heap, args, 0);
    let wake = number(ctx.heap, args, 1).unwrap_or(-1);
    let timeout = number(ctx.heap, args, 2).unwrap_or(-1);
    let Some(fd) = fd else {
        return Errors::raise_with(
            ctx.vm,
            ctx.heap,
            ctx.state,
            VmError::InvalidOperandType,
            "poller.wait expects an fd",
        );
    };
    let events = ctx
        .heap
        .enter_syscall(|| imp::wait(fd as i32, wake as i32, timeout));
    match events {
        Ok(events) => {
            let HostCtx { heap, state, .. } = ctx;
            state.handle_scope(|scope| {
                let mut values = Vec::with_capacity(events.len() * 2);
                for (id, mask) in events {
                    values.push(Smi::new(id as i64).into_tagged());
                    values.push(Smi::new(mask).into_tagged());
                }
                let values = scope.stage(&values);
                heap.new_array(&scope, values).erase()
            })
        }
        Err(error) => os_error(ctx, error),
    }
}

/// `poller.wake(fd, wake)` -> nil
fn poller_wake<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Tagged<'a, Value> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        return Errors::raise_with(
            vm,
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.wake expects an fd",
        );
    };
    let wake = number(heap, args, 1).unwrap_or(-1);
    let _ = imp::wake(fd as i32, wake as i32);
    heap.known().undefined.get(heap).erase()
}

/// `poller.close(fd, wake)` -> nil
fn poller_close<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Tagged<'a, Value> {
    let HostCtx { heap, .. } = ctx;
    let fd = number(heap, args, 0).unwrap_or(-1) as i32;
    let wake = number(heap, args, 1).unwrap_or(-1) as i32;
    imp::close(fd, wake);
    heap.known().undefined.get(heap).erase()
}

/// `poller.setNonBlocking(fd)` -> nil
fn poller_set_nonblocking<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> Tagged<'a, Value> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        return Errors::raise_with(
            vm,
            heap,
            state,
            VmError::InvalidOperandType,
            "setNonBlocking expects an fd",
        );
    };
    #[cfg(unix)]
    unsafe {
        let flags = libc::fcntl(fd as i32, libc::F_GETFL);
        if flags < 0 {
            let error = io::Error::last_os_error();
            return Errors::raise_with(vm, heap, state, VmError::OsError, &error.to_string());
        }
        if libc::fcntl(fd as i32, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            let error = io::Error::last_os_error();
            return Errors::raise_with(vm, heap, state, VmError::OsError, &error.to_string());
        }
    }
    #[cfg(not(unix))]
    {
        return Errors::raise_with(
            vm,
            heap,
            state,
            VmError::OsError,
            "setNonBlocking is not implemented",
        );
    }
    heap.known().undefined.get(heap).erase()
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{ERROR, HUP, OP_ADD, OP_DEL, OP_MOD, READABLE, WRITABLE};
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

    fn mask(events: i64) -> u32 {
        let mut mask = 0;
        if events & READABLE != 0 {
            mask |= libc::EPOLLIN | libc::EPOLLRDHUP;
        }
        if events & WRITABLE != 0 {
            mask |= libc::EPOLLOUT;
        }
        if events & ERROR != 0 {
            mask |= libc::EPOLLERR;
        }
        if events & HUP != 0 {
            mask |= libc::EPOLLHUP;
        }
        mask as u32
    }

    fn arm(fd: i32, op: i32, target: i32, events: i64, id: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: mask(events) | libc::EPOLLET as u32,
            u64: id,
        };
        if unsafe { libc::epoll_ctl(fd, op, target, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn ctl(fd: i32, op: i64, target: i32, events: i64, id: u64) -> io::Result<i32> {
        match op {
            OP_ADD => {
                if let Err(error) = arm(fd, libc::EPOLL_CTL_ADD, target, events, id) {
                    if error.raw_os_error() == Some(libc::EEXIST) {
                        arm(fd, libc::EPOLL_CTL_MOD, target, events, id)?;
                    } else {
                        return Err(error);
                    }
                }
            }
            OP_MOD => {
                if let Err(error) = arm(fd, libc::EPOLL_CTL_MOD, target, events, id) {
                    if error.raw_os_error() == Some(libc::ENOENT) {
                        arm(fd, libc::EPOLL_CTL_ADD, target, events, id)?;
                    } else {
                        return Err(error);
                    }
                }
            }
            OP_DEL => {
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
            _ => {}
        }
        Ok(0)
    }

    pub fn wait(fd: i32, wake: i32, timeout: i64) -> io::Result<Vec<(u64, i64)>> {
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
            let mut result = 0;
            let flags = event.events as i32;
            if flags & (libc::EPOLLIN | libc::EPOLLRDHUP) != 0 {
                result |= READABLE;
            }
            if flags & libc::EPOLLOUT != 0 {
                result |= WRITABLE;
            }
            if flags & libc::EPOLLERR != 0 {
                result |= ERROR;
            }
            if flags & libc::EPOLLHUP != 0 {
                result |= HUP | READABLE | WRITABLE;
            }
            if flags & libc::EPOLLERR != 0 {
                result |= READABLE | WRITABLE;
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
    use super::{ERROR, HUP, OP_ADD, OP_DEL, OP_MOD, READABLE, WRITABLE};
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

    pub fn ctl(fd: i32, op: i64, target: i32, events: i64, id: u64) -> io::Result<i32> {
        let mut changes = Vec::with_capacity(2);
        match op {
            OP_ADD | OP_MOD => {
                let flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR;
                if events & READABLE != 0 {
                    changes.push(change(target, libc::EVFILT_READ, id, flags));
                }
                if events & WRITABLE != 0 {
                    changes.push(change(target, libc::EVFILT_WRITE, id, flags));
                }
            }
            OP_DEL => {
                let flags = libc::EV_DELETE;
                changes.push(change(target, libc::EVFILT_READ, id, flags));
                changes.push(change(target, libc::EVFILT_WRITE, id, flags));
            }
            _ => {}
        }
        for change in &changes {
            let status =
                unsafe { libc::kevent(fd, change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if status < 0 {
                let error = io::Error::last_os_error();
                if op != OP_DEL || error.raw_os_error() != Some(libc::ENOENT) {
                    return Err(error);
                }
            }
        }
        Ok(0)
    }

    pub fn wait(fd: i32, _wake: i32, timeout: i64) -> io::Result<Vec<(u64, i64)>> {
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
            let mut result = 0;
            if event.filter == libc::EVFILT_READ {
                result |= READABLE;
            }
            if event.filter == libc::EVFILT_WRITE {
                result |= WRITABLE;
            }
            if event.flags & libc::EV_EOF != 0 {
                result |= HUP | READABLE | WRITABLE;
            }
            if event.flags & libc::EV_ERROR != 0 {
                result |= ERROR | READABLE | WRITABLE;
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
    use std::io;

    pub fn create() -> io::Result<(i32, i32)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "poller is not implemented",
        ))
    }

    pub fn ctl(_fd: i32, _op: i64, _target: i32, _events: i64, _id: u64) -> io::Result<i32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "poller is not implemented",
        ))
    }

    pub fn wait(_fd: i32, _wake: i32, _timeout: i64) -> io::Result<Vec<(u64, i64)>> {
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
