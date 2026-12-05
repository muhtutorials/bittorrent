use crate::BitVec;
use crate::DotTorrent;
use crate::peer::{PeerMessage, peer_from_addr};
use crate::scheduler::{PieceSize, Scheduler, SchedulerMessage};
use crate::tracker::PeerAddrs;
use serde::Deserialize;
use std::collections::VecDeque;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::oneshot;
use tokio::{select, spawn};

const MAX_CONNS: usize = 5;

pub(crate) struct Torrent {
    state: TorrentState,
    tx: Sender<TorrentMessage>,
    rx: Receiver<TorrentMessage>,
    routes: Routes,
}

impl Torrent {
    pub(crate) fn new(
        state: TorrentState,
        tx: Sender<TorrentMessage>,
        rx: Receiver<TorrentMessage>,
    ) -> Self {
        let (scheduler_tx, scheduler_rx) = channel(1024);
        let piece_size = PieceSize {
            tor_len: state.dot_torrent.length(),
            piece_len: state.dot_torrent.info.piece_length,
            piece_count: state.dot_torrent.info.pieces.0.len(),
        };
        let bit_field = state.pieces.clone();
        spawn(async move {
            Scheduler::new(bit_field, piece_size, scheduler_rx)
                .run()
                .await;
        });
        let bit_field = state.pieces.clone();
        let (peer_connector_tx, peer_connector_rx) = channel(1024);
        let mut pc = PeerConnector::new(
            state.info_hash,
            bit_field,
            MAX_CONNS,
            peer_connector_rx,
            tx.clone(),
        );
        spawn(async move {
            pc.run().await;
        });
        let routes = Routes {
            scheduler: scheduler_tx,
            peer_connector: peer_connector_tx,
        };
        Self {
            state,
            tx,
            rx,
            routes,
        }
    }

    pub(crate) async fn run(&mut self) {
        while let Some(msg) = self.rx.recv().await {
            match msg {
                // TODO: maybe eliminate this branch and send directly
                TorrentMessage::PeerAddrs(addrs) => {
                    self.routes.peer_connector.send(addrs);
                }
                TorrentMessage::AddPeer(peer) => {
                    self.routes.scheduler.send(SchedulerMessage::AddPeer(peer));
                }
                TorrentMessage::RemovePeer(addr) => {
                    self.routes
                        .scheduler
                        .send(SchedulerMessage::RemovePeer(addr));
                }
                TorrentMessage::Stats(tx) => {
                    tx.send(AnnounceStats {
                        uploaded: self.state.uploaded.load(Ordering::Relaxed),
                        downloaded: self.state.downloaded.load(Ordering::Relaxed),
                        left: self.state.left.load(Ordering::Relaxed),
                    });
                }
            }
        }
    }
}

#[derive(Deserialize, Clone)]
pub(crate) struct TorrentSnapshot {
    pub(crate) id: usize,
    pub(crate) path: PathBuf,
    pub(crate) dot_torrent: DotTorrent,
    pub(crate) info_hash: [u8; 20],
    pub(crate) pieces: BitVec,
    pub(crate) uploaded: usize,
    pub(crate) downloaded: usize,
    pub(crate) left: usize,
    pub(crate) finished: bool,
    pub(crate) file_exists: bool,
}

impl TorrentSnapshot {
    pub(crate) fn into_state(self) -> TorrentState {
        TorrentState {
            id: self.id,
            path: self.path,
            dot_torrent: self.dot_torrent,
            info_hash: self.info_hash,
            pieces: Arc::new(Mutex::new(self.pieces)),
            uploaded: AtomicUsize::new(self.uploaded),
            downloaded: AtomicUsize::new(self.downloaded),
            left: AtomicUsize::new(self.left),
            finished: AtomicBool::new(self.finished),
            file_exists: self.file_exists,
        }
    }
}

pub(crate) struct TorrentState {
    pub(crate) id: usize,
    pub(crate) path: PathBuf,
    pub(crate) dot_torrent: DotTorrent,
    pub(crate) info_hash: [u8; 20],
    pub(crate) pieces: Arc<Mutex<BitVec>>,
    pub(crate) uploaded: AtomicUsize,
    pub(crate) downloaded: AtomicUsize,
    pub(crate) left: AtomicUsize,
    pub(crate) finished: AtomicBool,
    pub(crate) file_exists: bool,
}

impl TorrentState {
    pub(crate) fn new(id: usize, path: PathBuf, dot_torrent: DotTorrent) -> anyhow::Result<Self> {
        let info_hash = dot_torrent.info_hash()?;
        let n_pieces = dot_torrent.info.pieces.0.len();
        let pieces = Arc::new(Mutex::new(BitVec::new(n_pieces)));
        let left = AtomicUsize::new(dot_torrent.length());
        Ok(Self {
            id,
            path,
            dot_torrent,
            info_hash,
            pieces,
            uploaded: AtomicUsize::new(0),
            downloaded: AtomicUsize::new(0),
            left,
            finished: AtomicBool::new(false),
            file_exists: false,
        })
    }

    pub(crate) fn to_snapshot(&self) -> TorrentSnapshot {
        let pieces = self.pieces.lock().unwrap().to_owned();
        TorrentSnapshot {
            id: self.id,
            path: self.path.clone(),
            dot_torrent: self.dot_torrent.clone(),
            info_hash: self.info_hash,
            pieces,
            uploaded: self.uploaded.load(Ordering::Relaxed),
            downloaded: self.downloaded.load(Ordering::Relaxed),
            left: self.left.load(Ordering::Relaxed),
            finished: self.finished.load(Ordering::Relaxed),
            file_exists: self.file_exists,
        }
    }
}

pub enum TorrentMessage {
    PeerAddrs(PeerAddrs),
    AddPeer(PeerHandle),
    RemovePeer(SocketAddrV4),
    Stats(oneshot::Sender<AnnounceStats>),
}

pub struct PeerHandle {
    pub addr: SocketAddrV4,
    pub bit_field: BitVec,
    pub tx: Sender<PeerMessage>,
}

pub struct AnnounceStats {
    pub uploaded: usize,
    pub downloaded: usize,
    pub left: usize,
}

struct PeerConnector {
    info_hash: [u8; 20],
    bit_field: Arc<Mutex<BitVec>>,
    addrs: VecDeque<SocketAddrV4>,
    in_use: Vec<SocketAddrV4>,
    sem: Arc<Semaphore>,
    rx: Receiver<PeerAddrs>,
    tor_tx: Sender<TorrentMessage>,
}

impl PeerConnector {
    fn new(
        info_hash: [u8; 20],
        bit_field: Arc<Mutex<BitVec>>,
        permits: usize,
        rx: Receiver<PeerAddrs>,
        tor_tx: Sender<TorrentMessage>,
    ) -> Self {
        Self {
            info_hash,
            bit_field,
            addrs: VecDeque::new(),
            in_use: Vec::new(),
            sem: Arc::new(Semaphore::new(permits)),
            rx,
            tor_tx,
        }
    }

    async fn run(&mut self) {
        loop {
            select! {
                Some(addrs) = self.rx.recv() => {
                    self.addrs = VecDeque::from(addrs.0);
                }
                Ok(permit) = self.sem.clone().acquire_owned(), if !self.addrs.is_empty() => {
                    let addr = self.addrs.pop_front().unwrap();
                    if self.in_use.contains(&addr) {
                        continue; // permit dropped, loop picks next
                    }
                    let info_hash = self.info_hash;
                    let bit_field = self.bit_field.clone();
                    let tor_tx = self.tor_tx.clone();
                    spawn(async move {
                        if let Err(err) = peer_from_addr(addr, info_hash, bit_field, tor_tx, permit).await {
                            // TODO: log error or do something else
                        };
                    });
                }
                else => break,
            }
        }
    }
}

struct Routes {
    scheduler: Sender<SchedulerMessage>,
    peer_connector: Sender<PeerAddrs>,
}
