use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::AudioRing;

pub enum DumpCmd {
    Stop { end_qpc: i64 },
    Abort,
}

/// Streams s16le stereo PCM from the ring buffer to disk while a long recording
/// is active. On stop it waits briefly for the loopback clock to reach the last
/// video boundary, then pads any remaining silence so audio and video match.
pub struct AudioDumper {
    tx: Sender<DumpCmd>,
    pub handle: Option<JoinHandle<()>>,
}

impl AudioDumper {
    pub fn start(ring: Arc<Mutex<AudioRing>>, path: PathBuf, start_qpc: i64) -> Self {
        let (tx, rx) = mpsc::channel::<DumpCmd>();
        let handle = thread::spawn(move || dumper_thread(ring, path, start_qpc, rx));
        Self {
            tx,
            handle: Some(handle),
        }
    }

    /// Signal end-of-audio at the given QPC and hand back the worker to join.
    pub fn stop(mut self, end_qpc: i64) -> Option<JoinHandle<()>> {
        let _ = self.tx.send(DumpCmd::Stop { end_qpc });
        self.handle.take()
    }
}

impl Drop for AudioDumper {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = self.tx.send(DumpCmd::Abort);
            let _ = h.join();
        }
    }
}

fn dumper_thread(
    ring: Arc<Mutex<AudioRing>>,
    path: PathBuf,
    start_qpc: i64,
    rx: mpsc::Receiver<DumpCmd>,
) {
    let Ok(file) = File::create(&path) else {
        // Still consume commands so stop() never blocks on a dead channel receiver.
        loop {
            match rx.recv() {
                Ok(DumpCmd::Stop { .. }) | Ok(DumpCmd::Abort) | Err(_) => break,
            }
        }
        return;
    };
    let mut w = BufWriter::with_capacity(1 << 16, file);

    // The ring is anchored when loopback capture starts, so frame indices are
    // valid even while the endpoint is silent; any region without packets is
    // padded with silence on read. Resolution stays lazy in case the anchor
    // ever arrives late (negative frame indices are handled by read_frames).
    let mut start_frame: Option<i64> = None;
    let mut next: i64 = 0;
    let mut stop_qpc: Option<i64> = None;
    let mut stop_end: Option<i64> = None;
    let mut stop_deadline: Option<Instant> = None;

    loop {
        if start_frame.is_none() {
            let resolved = ring.lock().unwrap().qpc_to_frame(start_qpc);
            if let Some(sf) = resolved {
                start_frame = Some(sf);
                next = sf;
            }
        }
        if let (Some(sf), Some(sq), None) = (start_frame, stop_qpc, stop_end) {
            let ef = ring.lock().unwrap().qpc_to_frame(sq).unwrap_or(sf);
            stop_end = Some(ef.max(sf));
        }

        let written = ring.lock().unwrap().written_frame();
        let deadline_hit = stop_deadline.map(|d| Instant::now() >= d).unwrap_or(false);
        let mut finishing = false;
        let limit: i64 = match start_frame {
            None => {
                if deadline_hit {
                    finishing = true;
                }
                0
            }
            Some(sf) => match stop_end {
                Some(end) => {
                    if written >= end || deadline_hit {
                        finishing = true;
                        end
                    } else {
                        written.max(next.min(end))
                    }
                }
                None => written.max(next.max(sf)),
            },
        };

        while next < limit {
            let n = ((limit - next) as usize).min(16384);
            let samples = ring.lock().unwrap().read_frames(next, n);
            // Windows is little-endian; bulk write the interleaved i16 frames.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    samples.as_ptr() as *const u8,
                    samples.len() * std::mem::size_of::<i16>(),
                )
            };
            if w.write_all(bytes).is_err() {
                let _ = w.flush();
                return;
            }
            next += n as i64;
        }
        if finishing {
            break;
        }

        let timeout = if stop_qpc.is_some() { 15 } else { 100 };
        match rx.recv_timeout(Duration::from_millis(timeout)) {
            Ok(DumpCmd::Stop { end_qpc }) => {
                stop_qpc = Some(end_qpc);
                stop_deadline = Some(Instant::now() + Duration::from_millis(1200));
            }
            Ok(DumpCmd::Abort) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // `stop()` drops its sender right after sending Stop. Keep the
                // grace window alive: while the endpoint is silent the loopback
                // clock has not reached end_qpc yet, and the deadline path below
                // pads the remainder with silence.
                if stop_qpc.is_none() {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
    let _ = w.flush();
}
