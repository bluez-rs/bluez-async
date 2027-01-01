//! Tests that a D-Bus daemon which doesn't answer a new connection doesn't affect existing ones.
//!
//! This uses a minimal fake D-Bus daemon, so doesn't need a real one or any Bluetooth adapter.

#![cfg(target_os = "linux")]

use bluez_async::{BluetoothSession, SpawnError};
use std::env;
use std::io::{self, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::process;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tokio::runtime::Runtime;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Authenticates a client, and replies to its `Hello` call.
fn accept_client(stream: &mut UnixStream) -> io::Result<()> {
    loop {
        let line = read_line(stream)?;
        if line.contains("AUTH") {
            stream.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")?;
        } else if line.starts_with("NEGOTIATE_UNIX_FD") {
            stream.write_all(b"AGREE_UNIX_FD\r\n")?;
        } else if line.starts_with("BEGIN") {
            break;
        }
    }

    let mut header = [0; 16];
    stream.read_exact(&mut header)?;
    let read_u32 = |offset| u32::from_ne_bytes(header[offset..offset + 4].try_into().unwrap());
    let (body_length, serial, fields_length) = (read_u32(4), read_u32(8), read_u32(12));
    let mut rest = vec![0; (fields_length.next_multiple_of(8) + body_length) as usize];
    stream.read_exact(&mut rest)?;
    assert!(rest.windows(5).any(|bytes| bytes == b"Hello"));

    // Method return, no reply expected, protocol version 1.
    let endianness = if cfg!(target_endian = "little") {
        b'l'
    } else {
        b'B'
    };
    let mut reply = vec![endianness, 2, 1, 1];
    // Length of the body, serial and length of the header fields.
    for value in [9u32, 1, 15] {
        reply.extend(value.to_ne_bytes());
    }
    // REPLY_SERIAL and SIGNATURE, padded to a multiple of 8 bytes.
    reply.extend([5, 1, b'u', 0]);
    reply.extend(serial.to_ne_bytes());
    reply.extend([8, 1, b'g', 0, 1, b's', 0, 0]);
    // The unique name of the client.
    reply.extend(4u32.to_ne_bytes());
    reply.extend(b":1.1\0");
    stream.write_all(&reply)
}

fn read_line(stream: &mut UnixStream) -> io::Result<String> {
    let mut line = vec![];
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

#[test]
fn drop_session_while_bus_does_not_answer_another() {
    let name = format!("bluez-async-test-{}", process::id());
    let listener =
        UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
    // SAFETY: This is the only test in this program, and no other thread uses the environment yet.
    unsafe { env::set_var("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:abstract={name}")) };

    thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        accept_client(&mut first).unwrap();
        // The second client starts to authenticate, but never gets an answer.
        let (mut second, _) = listener.accept().unwrap();
        second.read_exact(&mut [0]).unwrap();
        // Meanwhile the connection to the first one is lost.
        drop(first);
        loop {
            thread::park();
        }
    });

    let runtime = Runtime::new().unwrap();
    let (join_handle, session) = runtime.block_on(BluetoothSession::new()).unwrap();
    let handle = runtime.handle().clone();
    thread::spawn(move || handle.block_on(BluetoothSession::new()).map(|_| ()));
    assert!(matches!(
        runtime.block_on(join_handle),
        Err(SpawnError::DbusConnectionLost(_)),
    ));

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        drop(session);
        sender.send(()).unwrap();
    });
    receiver
        .recv_timeout(TIMEOUT)
        .expect("Dropping a session was blocked by another one being established.");
}
