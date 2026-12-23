//! The one way out of a sandbox without a network.
//!
//! Inside, a small helper listens on the sandbox's own `127.0.0.1` and hands the listening socket to
//! Rizy through a socket that it was given. Then it becomes the real program. So the gate answers
//! connections that are made in a network it has no other part in, and serves no other sandbox.

use rustix::{
    io::Errno,
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    },
};
use std::{
    ffi::OsString,
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    net::{Ipv4Addr, TcpListener},
    os::{
        fd::{AsFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::Command,
};
use tokio::io::Interest;

/// Where programs find the gate. Nothing else is in the sandbox's network, so it is always free.
pub const PORT: u16 = 3128;

/// The helper's whole work. Its arguments are the number of an inherited socket and the program to
/// become, with that program's arguments. It returns only if something went wrong, and says what.
///
/// Call this only from a program that does nothing else, at its start.
#[must_use]
pub fn open_way_out(mut arguments: impl Iterator<Item = OsString>) -> String {
    let number = arguments.next().and_then(|n| n.to_str()?.parse().ok());
    let (Some(number), Some(program)) = (number, arguments.next()) else {
        return "this program is only for Rizy's own use".into();
    };
    // SAFETY: Rizy opened it for this process and names it here. Nothing else uses it.
    let socket = unsafe { OwnedFd::from_raw_fd(number) };
    if let Err(error) = hand_over(&socket.into()) {
        return format!("the way out cannot be opened: {error}");
    }
    let error = Command::new(&program).args(arguments).exec();
    format!("{} cannot be started: {error}", program.display())
}

fn hand_over(socket: &UnixStream) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT))?;
    let files = [listener.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut message = SendAncillaryBuffer::new(&mut space);
    if !message.push(SendAncillaryMessage::ScmRights(&files)) {
        return Err(io::Error::other("no room for the socket"));
    }
    let sent = sendmsg(
        socket,
        &[IoSlice::new(b"!")],
        &mut message,
        SendFlags::empty(),
    )?;
    (sent == 1).then_some(()).ok_or_else(|| Errno::IO.into())
}

/// Waits for the socket that the helper hands over. Returns nothing if the helper never did.
pub async fn receive(socket: UnixStream) -> io::Result<Option<tokio::net::TcpListener>> {
    socket.set_nonblocking(true)?;
    let socket = tokio::net::UnixStream::from_std(socket)?;
    let take = || {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut message = RecvAncillaryBuffer::new(&mut space);
        let mut byte = [0];
        recvmsg(
            &socket,
            &mut [IoSliceMut::new(&mut byte)],
            &mut message,
            RecvFlags::CMSG_CLOEXEC,
        )?;
        let mut files = message.drain().filter_map(|part| match part {
            RecvAncillaryMessage::ScmRights(mut files) => files.next(),
            _ => None,
        });
        Ok(files.next())
    };
    let Some(file) = socket.async_io(Interest::READABLE, take).await? else {
        return Ok(None);
    };
    let listener = TcpListener::from(file);
    listener.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(listener).map(Some)
}
