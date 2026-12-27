use crate::remote_bridge::daemon::{next_connection, relay};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::channel;
use std::time::Duration;

/// `std::io::copy` fails this: it splices, and the kernel then keeps the pipe locked while the
/// socket is idle, so the reader never sees what has already been written.
#[test]
fn relayed_data_can_be_read_while_the_connection_stays_open_and_idle() {
    let (mut source, near) = UnixStream::pair().unwrap();
    let mut pipe = [0; 2];
    // SAFETY: a valid array of two descriptors, each owned by exactly one `File` below.
    let (mut read_end, write_end) = unsafe {
        assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
        (
            std::fs::File::from_raw_fd(pipe[0]),
            std::fs::File::from_raw_fd(pipe[1]),
        )
    };
    std::thread::spawn(move || relay(near, write_end));
    source.write_all(b"hello").unwrap();
    std::thread::sleep(Duration::from_millis(100));

    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut heard = [0; 5];
        read_end.read_exact(&mut heard).unwrap();
        tx.send(heard).unwrap();
    });
    let heard = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the reader is blocked");
    assert_eq!(&heard, b"hello");
    drop(source);
}

#[tokio::test(start_paused = true)]
async fn running_out_of_file_descriptors_does_not_end_the_server() {
    let mut answers = vec![
        Ok("a connection"),
        Err(std::io::Error::from_raw_os_error(libc::EMFILE)),
        Err(std::io::Error::from_raw_os_error(libc::EMFILE)),
    ];
    let connection = next_connection(|| std::future::ready(answers.pop().unwrap())).await;
    assert_eq!(connection, "a connection");
}
