use crate::BLOCK_SIZE;
use crate::BitVec;
use crate::peer::PeerMessage;
use crate::torrent::PeerHandle;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddrV4;
use std::sync::{Arc, Mutex};
use tokio::select;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::time::{Duration, MissedTickBehavior, interval};

pub(crate) struct Scheduler {
    pieces: Arc<Mutex<BitVec>>,
    piece_size: PieceSize,
    peers: HashMap<SocketAddrV4, (BitVec, Sender<PeerMessage>)>,
    piece_qu: PieceQu,
    // piece that wasn't completely requested during one tick
    partial_piece: Option<PartialPiece>,
    // Blocks that got lost during request.
    // `HashMap<piece_i, VecDeque<block_i>>`
    retry_blocks: HashMap<usize, VecDeque<usize>>,
    // Order in which pieces should be retried.
    // `VecDeque<piece_i>`
    retry_order: VecDeque<usize>,
    rx: Receiver<SchedulerMessage>,
}

impl Scheduler {
    pub(crate) fn new(
        pieces: Arc<Mutex<BitVec>>,
        piece_size: PieceSize,
        rx: Receiver<SchedulerMessage>,
    ) -> Self {
        Self {
            pieces,
            piece_size,
            peers: HashMap::new(),
            piece_qu: PieceQu::new(),
            partial_piece: None,
            retry_blocks: HashMap::new(),
            retry_order: VecDeque::new(),
            rx,
        }
    }

    pub(crate) async fn run(mut self) {
        let mut tick = interval(Duration::from_millis(10));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            select! {
                msg = self.rx.recv() => match msg {
                    Some(m) => self.handle_message(m).await,
                    None => { return; }, // all senders dropped
                },
                _ = tick.tick() => { self.request_pieces().await; },
            }
        }
    }

    async fn handle_message(&mut self, msg: SchedulerMessage) {
        match msg {
            SchedulerMessage::AddPeer(peer) => {
                let pieces = self.pieces.lock().unwrap();
                peer.bit_field
                    .ones()
                    .filter(|&piece_i| !pieces.has(piece_i))
                    .for_each(|piece_i| self.piece_qu.add(piece_i));
                self.peers.insert(peer.addr, (peer.bit_field, peer.tx));
            }
            SchedulerMessage::RemovePeer(addr) => {
                if let Some((bit_field, _)) = self.peers.remove(&addr) {
                    let pieces = self.pieces.lock().unwrap();
                    bit_field
                        .ones()
                        .filter(|&piece_i| !pieces.has(piece_i))
                        .for_each(|piece_i| self.piece_qu.remove(piece_i));
                };
            }
            SchedulerMessage::Have(addr, piece_i) => {
                if let Some((bit_field, _)) = self.peers.get_mut(&addr) {
                    bit_field.set(piece_i);
                    self.piece_qu.add(piece_i);
                };
            }
        }
    }

    // TODO: drain partial piece and retry blocks
    async fn request_pieces(&mut self) {
        let mut dead_peers = Vec::new();
        let max_blocks_sent = 32 * self.peers.len();
        let mut blocks_sent = 0;
        let max_fulls = self.peers.len();
        let mut fulls = 0;
        'piece_loop: while let Some(piece_i) = self.piece_qu.pop() {
            let mut peer_list = Vec::with_capacity(self.peers.len());
            for (addr, (bit_field, tx)) in &self.peers {
                if bit_field.has(piece_i) {
                    peer_list.push((addr, tx));
                }
            }
            let piece_size = self.piece_size.calculate(piece_i);
            let n_blocks = (piece_size + BLOCK_SIZE - 1) / BLOCK_SIZE;
            let mut blocks: VecDeque<usize> = (0..n_blocks).collect();
            'peer_loop: for (addr, tx) in peer_list {
                loop {
                    let Some(block_i) = blocks.pop_front() else {
                        continue 'piece_loop;
                    };
                    let msg = PeerMessage::Block {
                        piece_size,
                        n_blocks,
                        piece_i,
                        block_i,
                    };
                    match tx.try_send(msg) {
                        Ok(_) => {
                            blocks_sent += 1;
                            if blocks_sent >= max_blocks_sent {
                                self.partial_piece = Some(PartialPiece { piece_i, blocks });
                                break 'piece_loop;
                            }
                        }
                        Err(TrySendError::Full(_)) => {
                            blocks.push_front(block_i);
                            fulls += 1;
                            if fulls >= max_fulls {
                                self.partial_piece = Some(PartialPiece { piece_i, blocks });
                                break 'piece_loop;
                            }
                            // Peer is full, try the next one.
                            continue 'peer_loop;
                        }
                        Err(TrySendError::Closed(_)) => {
                            blocks.push_front(block_i);
                            dead_peers.push(addr.clone());
                            continue 'peer_loop;
                        }
                    }
                }
            }
        }
        for addr in dead_peers {
            self.peers.remove(&addr);
        }
    }
}

// async fn scheduler_task(mut s: Scheduler, rx: Receiver<SchedulerMessage>) {
//     let mut ticker = tokio::time::interval(Duration::from_millis(100));
//     loop {
//         tokio::select! {
//             msg = rx.recv() => match msg {
//                 Some(SchedulerMessage::Have(addr, idx)) => {
//                     s.piece_qu.add_availability(idx, addr); // update rarity in place
//                 }
//                 Some(SchedulerMessage::Done(idx)) => {
//                     s.piece_qu.remove(idx);                  // no longer needed
//                 }
//                 Some(SchedulerMessage::Peer((addr, bv, tx))) => {
//                     s.on_peer(addr, bv, tx);
//                 }
//                 None => break,
//             },
//             _ = ticker.tick() => {
//                 // pop from the rarity queue and hand out requests
//                 while let Some((idx, peer)) = s.piece_qu.pop_rarest_available() {
//                     if let Some(tx) = s.peers.lock().unwrap().get(&peer) {
//                         let _ = tx.send(idx); // non-blocking send to peer thread
//                     }
//                 }
//             }
//         }
//     }
// }

pub(crate) enum SchedulerMessage {
    AddPeer(PeerHandle),
    RemovePeer(SocketAddrV4),
    Have(SocketAddrV4, usize),
}

struct PieceQu {
    buckets: Vec<HashSet<usize>>,
    // bucket index of piece inside `buckets`
    bucket_of: HashMap<usize, usize>,
    min_bucket: usize,
}

impl PieceQu {
    fn new() -> Self {
        Self {
            // NOTE: First element is always an empty set which signifies zero
            // count of a piece. Only used for correct offset for the rest of
            // piece counts. Second element avoids an if statement when the first
            // instance of a piece is added.
            buckets: vec![HashSet::new(); 2],
            bucket_of: HashMap::new(),
            min_bucket: 0,
        }
    }

    fn add(&mut self, piece_i: usize) {
        match self.bucket_of.entry(piece_i) {
            Entry::Occupied(mut entry) => {
                let bucket_i = *entry.get();
                let new_bucket_i = bucket_i + 1;
                // insert updated `bucket_i` into `bucket_of`
                entry.insert(new_bucket_i);
                self.buckets[bucket_i].remove(&piece_i);
                if self.buckets.len() <= new_bucket_i {
                    self.buckets.push(HashSet::new());
                }
                self.buckets[new_bucket_i].insert(piece_i);
                if self.min_bucket == bucket_i && self.buckets[bucket_i].len() == 0 {
                    self.min_bucket = bucket_i + 1;
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(1);
                self.buckets[1].insert(piece_i);
                self.min_bucket = 1;
            }
        }
    }

    fn remove(&mut self, piece_i: usize) {
        match self.bucket_of.entry(piece_i) {
            Entry::Occupied(mut entry) => {
                let bucket_i = *entry.get();
                if bucket_i > 1 {
                    let new_bucket_i = bucket_i - 1;
                    entry.insert(new_bucket_i);
                    self.buckets[new_bucket_i].insert(piece_i);
                    self.min_bucket = self.min_bucket.min(new_bucket_i);
                } else {
                    entry.remove();
                }
                self.buckets[bucket_i].remove(&piece_i);
            }
            Entry::Vacant(_) => {
                debug_assert!(
                    false,
                    "PieceQu::remove: `piece_i` is not in the `bucket_of`"
                );
            }
        }
    }

    fn pop(&mut self) -> Option<usize> {
        // Lazily advance min_bucket past empty buckets.
        while self.buckets[self.min_bucket].is_empty() && self.min_bucket < self.buckets.len() {
            self.min_bucket += 1;
        }
        if self.min_bucket >= self.buckets.len() {
            return None; // nothing left
        }
        // Pop any element from the set.
        let &piece_i = self.buckets[self.min_bucket].iter().next()?;
        self.bucket_of.remove(&piece_i);
        self.buckets[self.min_bucket].remove(&piece_i);
        Some(piece_i)
    }
}

// for each peer:
//     while peer.pipeline not full:
//     block = scheduler.pick_next_block(peer)
//     peer.request(block)          # may belong to ANY in-progress piece
//
// on block received from peer:
//     mark block done
//     if piece fully received: verify hash, mark complete/failed
//     scheduler.notify(peer)           # peer will request another block

pub(crate) struct PieceSize {
    pub(crate) tor_len: usize,
    pub(crate) piece_len: usize,
    pub(crate) piece_count: usize,
}

impl PieceSize {
    fn calculate(&self, piece_i: usize) -> usize {
        if piece_i == self.piece_count - 1 {
            // calculates last piece's length
            self.tor_len % self.piece_len
        } else {
            self.piece_len
        }
    }
}

struct PartialPiece {
    piece_i: usize,
    blocks: VecDeque<usize>,
}
