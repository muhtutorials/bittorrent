use crate::BLOCK_SIZE;
use crate::bit_vec::BitVec;
use crate::torrent::{PeerHandle, TorrentMessage};
use anyhow::{Context, bail};
use bytes::{Buf, BufMut, BytesMut};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::net::SocketAddrV4;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::{select, spawn};
use tokio_util::codec::{Decoder, Encoder, Framed};
use tokio_util::sync::CancellationToken;

pub(crate) async fn peer_from_addr(
    addr: SocketAddrV4,
    info_hash: [u8; 20],
    pieces: Arc<Mutex<BitVec>>,
    tor_tx: Sender<TorrentMessage>,
    conn_permit: OwnedSemaphorePermit,
) -> anyhow::Result<()> {
    let mut conn = TcpStream::connect(addr).await.context("connect to peer")?;
    let mut handshake = Handshake::new(info_hash, *b"00112233445566778899");
    // Safety: Handshake is POD with repr(C)
    let handshake_bytes = handshake.as_bytes_mut();
    conn.write_all(handshake_bytes)
        .await
        .context("write handshake")?;
    conn.read_exact(handshake_bytes)
        .await
        .context("read handshake")?;
    let handshake = Handshake::ref_from_bytes(handshake_bytes);
    anyhow::ensure!(handshake.length == 19);
    anyhow::ensure!(handshake.bittorrent == *b"BitTorrent protocol");
    let (sink, mut stream) = Framed::new(conn, MessageFramer).split();
    let msg = stream
        .next()
        .await
        .expect("peer always sends a bitfield")
        .context("peer message was invalid")?;
    anyhow::ensure!(msg.typ == MessageType::Bitfield);
    let bit_field = BitVec::from_vec(msg.payload);
    let pieces = pieces.lock().await;
    if !pieces.zeros().any(|x| bit_field.ones().any(|y| y == x)) {
        bail!("`peer_from_addr`: peer dropped since it doesn't have any pieces for download");
    };
    let addr_clone = addr.clone();
    let (peer_tx, peer_rx) = channel(32);
    // TODO: what buffer size should be here?
    let (choke_tx, choke_rx) = channel(16);
    let (permit_tx, permit_rx) = channel(32);
    let tor_rx_clone1 = tor_tx.clone();
    let tor_rx_clone2 = tor_tx.clone();
    let token = CancellationToken::new();
    let token_clone = token.clone();
    // Connection permit is cloned into two "parts" so that it's
    // only dropped when both writer and reader threads exit.
    let conn_permit = Arc::new(conn_permit);
    let conn_permit_clone = Arc::clone(&conn_permit);
    spawn(async move {
        PeerSender::new(
            addr,
            sink,
            peer_rx,
            choke_rx,
            permit_tx,
            tor_rx_clone1,
            token,
            conn_permit,
        )
        .run()
        .await;
    });
    spawn(async move {
        PeerReceiver::new(
            addr_clone,
            stream,
            permit_rx,
            choke_tx,
            tor_rx_clone2,
            token_clone,
            conn_permit_clone,
        )
        .run()
        .await;
    });
    tor_tx
        .send(TorrentMessage::AddPeer(PeerHandle {
            addr,
            bit_field,
            tx: peer_tx,
        }))
        .await
        .context("send to `Torrent` task")?;
    Ok(())
}

pub(crate) struct PeerSender {
    addr: SocketAddrV4,
    sink: SplitSink<Framed<TcpStream, MessageFramer>, Message>,
    rx: Receiver<PeerMessage>,
    choke_rx: Receiver<ChokeCmd>,
    permit_tx: Sender<(u64, OwnedSemaphorePermit)>,
    tor_tx: Sender<TorrentMessage>,
    c_tok: CancellationToken,
    _conn_permit: Arc<OwnedSemaphorePermit>,
    sem: Arc<Semaphore>,
    choked: bool,
}

impl PeerSender {
    fn new(
        addr: SocketAddrV4,
        sink: SplitSink<Framed<TcpStream, MessageFramer>, Message>,
        rx: Receiver<PeerMessage>,
        choke_rx: Receiver<ChokeCmd>,
        permit_tx: Sender<(u64, OwnedSemaphorePermit)>,
        tor_tx: Sender<TorrentMessage>,
        c_tok: CancellationToken,
        conn_permit: Arc<OwnedSemaphorePermit>,
    ) -> Self {
        Self {
            addr,
            sink,
            rx,
            choke_rx,
            permit_tx,
            tor_tx,
            c_tok,
            _conn_permit: conn_permit,
            sem: Arc::new(Semaphore::new(32)),
            choked: true,
        }
    }

    async fn run(&mut self) {
        loop {
            select! {
                // TODO: if choked reply somehow
                msg = self.rx.recv(), if !self.choked => {
                    match msg {
                        Some(msg) => {
                            match msg {
                                PeerMessage::Block { piece_size, n_blocks, piece_i, block_i } => {
                                    let block_size = if block_i == n_blocks - 1 {
                                        piece_size % BLOCK_SIZE
                                    } else {
                                        BLOCK_SIZE
                                    } as u32;
                                    let mut req = PieceRequest::new(piece_i as u32, block_i as u32, block_size);
                                    let payload = Vec::from(req.as_bytes_mut());
                                    let msg = Message {
                                        typ: MessageType::Request,
                                        payload,
                                    };
                                    let permit = self.sem.clone().acquire_owned().await.unwrap();
                                    match self.sink.send(msg).await {
                                        Ok(()) => {
                                            let block = to_block_key(piece_i as u32, block_i as u32);
                                            if self.permit_tx.send((block, permit)).await.is_err() {
                                                break;
                                            };
                                        }
                                        Err(e) => {
                                            match e.kind() {
                                                // TODO: not completely clear which error should be retried
                                                // and which should drop the peer
                                                ErrorKind::Interrupted
                                                    | ErrorKind::TimedOut
                                                    | ErrorKind::WouldBlock
                                                    | ErrorKind::WriteZero => {
                                                }
                                                _ => {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        None => break,
                    }
                }
                cmd = self.choke_rx.recv() => {
                    match cmd {
                        Some(ChokeCmd::Choke) => self.choked = true,
                        Some(ChokeCmd::Unchoke) => self.choked = false,
                        None => break,
                    }
                }
                _ = self.c_tok.cancelled() => { return; }
            }
        }
        self.c_tok.cancel();
        _ = self.tor_tx.send(TorrentMessage::RemovePeer(self.addr));
    }
}

pub(crate) struct PeerReceiver {
    addr: SocketAddrV4,
    stream: SplitStream<Framed<TcpStream, MessageFramer>>,
    // inflight requests
    inflight: HashMap<u64, OwnedSemaphorePermit>,
    permit_rx: Receiver<(u64, OwnedSemaphorePermit)>,
    // chokes
    choke_tx: Sender<ChokeCmd>,
    tor_tx: Sender<TorrentMessage>,
    c_tok: CancellationToken,
    _conn_permit: Arc<OwnedSemaphorePermit>,
}

impl PeerReceiver {
    fn new(
        addr: SocketAddrV4,
        stream: SplitStream<Framed<TcpStream, MessageFramer>>,
        permit_rx: Receiver<(u64, OwnedSemaphorePermit)>,
        choke_tx: Sender<ChokeCmd>,
        tor_tx: Sender<TorrentMessage>,
        c_tok: CancellationToken,
        conn_permit: Arc<OwnedSemaphorePermit>,
    ) -> Self {
        Self {
            addr,
            stream,
            inflight: HashMap::with_capacity(32),
            permit_rx,
            choke_tx,
            tor_tx,
            c_tok,
            _conn_permit: conn_permit,
        }
    }

    async fn run(&mut self) {
        loop {
            select! {
                msg = self.stream.next() => {
                    match msg {
                        Some(msg) => {
                            let Ok(msg) = msg else { break; };
                            match msg.typ {
                                MessageType::Choke => {
                                    if self.choke_tx.send(ChokeCmd::Choke).await.is_err() {
                                        break;
                                    };
                                }
                                MessageType::Unchoke => {
                                    if self.choke_tx.send(ChokeCmd::Unchoke).await.is_err() {
                                        break;
                                    };
                                }
                                MessageType::Interested
                                | MessageType::NotInterested
                                | MessageType::Request
                                | MessageType::Cancel => {
                                    // not allowing request for now
                                }
                                MessageType::Have => {
                                    if msg.payload.len() != 4 {
                                        continue;
                                    }
                                    let piece_i = u32::from_be_bytes(
                                        [msg.payload[0],
                                        msg.payload[1],
                                        msg.payload[2],
                                        msg.payload[3]],
                                    ) as usize;
                                    if self.tor_tx.send(TorrentMessage::Have(self.addr, piece_i)).await.is_err() {
                                        break;
                                    }
                                }
                                MessageType::Bitfield => { break; }
                                MessageType::Piece => {
                                    let piece_response = PieceResponse::ref_from_bytes(&msg.payload[..])
                                        .expect("always get all `PieceResponse` fields from peer");
                                    let block_key = to_block_key(piece_response.index(), piece_response.begin());
                                    if self.inflight.remove(&block_key).is_some() {
                                        // TODO: pass the block to cache
                                    }
                                }
                            }
                        }
                        None => { break; }
                    }
                }
                msg = self.permit_rx.recv() => {
                    match msg {
                        Some((block, permit)) => { self.inflight.insert(block, permit); }
                        None => { break; }
                    }
                }
                _ = self.c_tok.cancelled() => { return; }
            }
        }
        self.c_tok.cancel();
        _ = self.tor_tx.send(TorrentMessage::RemovePeer(self.addr));
    }

    // pub(crate) async fn participate(
    //     &mut self,
    //     piece_i: usize,
    //     piece_size: usize,
    //     n_blocks: usize,
    //     job_tx: AsyncSender<usize>,
    //     job_rx: AsyncReceiver<usize>,
    //     done_tx: Sender<Message>,
    // ) -> anyhow::Result<()> {
    //     anyhow::ensure!(self.has_piece(piece_i));
    //     self.stream
    //         .send(Message {
    //             typ: MessageType::Interested,
    //             payload: Vec::new(),
    //         })
    //         .await
    //         .context("send interested message")?;
    //     // TODO: timeout, error and return block to submit if next() timed out
    //     'job: loop {
    //         while self.chocked {
    //             let msg = self
    //                 .conn
    //                 .next()
    //                 .await
    //                 .expect("peer always sends an unchoke")
    //                 .context("peer message was invalid")?;
    //             match msg.typ {
    //                 MessageType::Choke => {
    //                     anyhow::bail!("peer sent unchoke while unchoked")
    //                 }
    //                 MessageType::Unchoke => {
    //                     self.chocked = false;
    //                     assert!(msg.payload.is_empty());
    //                     break;
    //                 }
    //                 MessageType::Interested => {
    //                     todo!();
    //                 }
    //                 MessageType::NotInterested => {
    //                     todo!();
    //                 }
    //                 MessageType::Have => {
    //                     // TODO: update bitfield
    //                     // TODO: add to list of peers for relevant piece
    //                     todo!();
    //                 }
    //                 MessageType::Bitfield => {
    //                     anyhow::bail!("peer sent bitfield after handshake")
    //                 }
    //                 MessageType::Request => {
    //                     todo!();
    //                 }
    //                 MessageType::Piece => {
    //                     // piece that we no longer need/are responsible for
    //                     todo!();
    //                 }
    //                 MessageType::Cancel => {
    //                     todo!();
    //                 }
    //             }
    //         }
    //         let Ok(block_i) = job_rx.recv().await else {
    //             break;
    //         };
    //         let block_size = if block_i == n_blocks - 1 {
    //             // calculate last block's size
    //             let modulo = piece_size % BLOCK_SIZE;
    //             if modulo == 0 { BLOCK_SIZE } else { modulo }
    //         } else {
    //             BLOCK_SIZE
    //         };
    //         let mut request = PieceRequest::new(
    //             piece_i as u32,
    //             (block_i * BLOCK_SIZE) as u32,
    //             block_size as u32,
    //         );
    //         let request_bytes = Vec::from(request.as_bytes_mut());
    //         self.conn
    //             .send(Message {
    //                 typ: MessageType::Request,
    //                 payload: request_bytes,
    //             })
    //             .await
    //             .with_context(|| format!("send request for block: {block_i}"))?;
    //         // TODO: timeout and return block to submit if timed out
    //         let mut msg;
    //         loop {
    //             msg = self
    //                 .conn
    //                 .next()
    //                 .await
    //                 .expect("peer always sends an unchoke")
    //                 .context("peer message was invalid")?;
    //             match msg.typ {
    //                 MessageType::Choke => {
    //                     assert!(msg.payload.is_empty());
    //                     self.chocked = true;
    //                     job_tx
    //                         .send(block_i)
    //                         .await
    //                         .expect("we still have a receiver");
    //                     continue 'job;
    //                 }
    //                 MessageType::Unchoke => {
    //                     anyhow::bail!("peer sent unchoke while unchoked")
    //                 }
    //                 MessageType::Interested
    //                 | MessageType::NotInterested
    //                 | MessageType::Request
    //                 | MessageType::Cancel => {
    //                     // not allowing request for now
    //                 }
    //                 MessageType::Have => {
    //                     // TODO: update bitfield
    //                     // TODO: add to list of peers for relevant piece
    //                 }
    //                 MessageType::Bitfield => {
    //                     anyhow::bail!("peer sent bitfield after handshake")
    //                 }
    //                 MessageType::Piece => {
    //                     let piece_response = PieceResponse::ref_from_bytes(&msg.payload[..])
    //                         .expect("always get all `PieceResponse` fields from peer");
    //                     if piece_response.index() as usize != piece_i
    //                         || piece_response.begin() as usize != block_i * BLOCK_SIZE
    //                     {
    //                         // piece that we no longer need/are responsible for
    //                     } else {
    //                         assert_eq!(piece_response.block().len(), block_size);
    //                         break;
    //                     }
    //                 }
    //             }
    //         }
    //         done_tx.send(msg).await
    //             .expect("receiver should not go away while there are active peers (us) and missing blocks (this one)");
    //     }
    //     Ok(())
    // }
}

pub(crate) enum PeerMessage {
    Block {
        piece_size: usize,
        n_blocks: usize,
        piece_i: usize,
        block_i: usize,
    },
}

pub enum ChokeCmd {
    Choke,
    Unchoke,
}

#[repr(C)]
pub struct Handshake {
    pub length: u8,
    pub bittorrent: [u8; 19],
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20]) -> Self {
        Self {
            length: 19,
            bittorrent: *b"BitTorrent protocol",
            reserved: [0; 8],
            info_hash,
            peer_id,
        }
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        let bytes = self as *mut Self as *mut [u8; size_of::<Self>()];
        unsafe { &mut *bytes }
    }

    pub fn ref_from_bytes(data: &[u8]) -> &Self {
        let handshake = data as *const [u8] as *const Self;
        unsafe { &*handshake }
    }
}

#[repr(C)]
pub struct PieceRequest {
    // piece index
    index: [u8; 4],
    // offset within the piece
    begin: [u8; 4],
    // requested data length
    length: [u8; 4],
}

impl PieceRequest {
    pub fn new(index: u32, begin: u32, length: u32) -> Self {
        Self {
            index: index.to_be_bytes(),
            begin: begin.to_be_bytes(),
            length: length.to_be_bytes(),
        }
    }

    pub fn index(&self) -> u32 {
        u32::from_be_bytes(self.index)
    }

    pub fn begin(&self) -> u32 {
        u32::from_be_bytes(self.begin)
    }

    pub fn length(&self) -> u32 {
        u32::from_be_bytes(self.length)
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        let bytes = self as *mut Self as *mut [u8; size_of::<Self>()];
        unsafe { &mut *bytes }
    }
}

#[repr(C)]
// NOTE: needs to be (and is)
// #[repr(packed)]
// but can't be marked as such because of the T: ?Sized part
pub struct PieceResponse<T: ?Sized = [u8]> {
    // piece index
    index: [u8; 4],
    // byte offset within the piece
    begin: [u8; 4],
    // block of data, which is a subset
    // of the piece specified by index
    block: T,
}

impl PieceResponse {
    // returns piece index
    pub fn index(&self) -> u32 {
        u32::from_be_bytes(self.index)
    }

    // returns byte offset within the piece
    pub fn begin(&self) -> u32 {
        u32::from_be_bytes(self.begin)
    }

    // returns block data
    pub fn block(&self) -> &[u8] {
        &self.block
    }

    const LEAD: usize = size_of::<PieceResponse<()>>();
    pub fn ref_from_bytes(data: &[u8]) -> Option<&Self> {
        let n = data.len();
        if n < Self::LEAD {
            return None;
        }
        // TODO: why do we need only block length?
        // NOTE: We need the length part of the fat pointer to PieceMessage
        // to hold the length of just the `block` field. And the only way
        // we can change the length of the fat pointer to PieceMessage is by
        // changing the length of the fat pointer to the slice, which we do
        // by slicing it. We can't slice it at the front
        // (as it would invalidate the ptr part of the fat pointer),
        // so we slice it at the back!
        let piece_message = &data[..n - Self::LEAD] as *const [u8] as *const PieceResponse;
        // Safety: PieceMessage is a POD with repr(c) and repr(packed),
        // and the fat pointer data length is the length of the trailing
        // dynamically sized type field (thanks to the LEAD offset).
        Some(unsafe { &*piece_message })
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub typ: MessageType,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MessageType {
    // Tells the peer: "I will not serve you any piece data."
    // You're still connected, but all outstanding requests
    // are implicitly dropped. Usually sent when you have too
    // many uploaders or the peer is leeching without uploading.
    Choke = 0,
    // Tells the peer: "I'm now willing to serve you data."
    // The peer can now send request messages.
    // This is the core of BitTorrent's tit-for-tat incentive:
    // you unchoke peers who upload to you.
    Unchoke = 1,
    // Tells the peer: "I want pieces you have that I don't."
    // Sent after seeing the peer's bitfield/have messages.
    // A peer typically only unchokes you if you've expressed interest.
    Interested = 2,
    // Tells the peer: "I don't need anything you have."
    // Sent when the peer has no pieces you're missing
    // (or you already have everything they offer).
    NotInterested = 3,
    // Tells the peer: "I just completed piece index N."
    // Format: <len=5><id=4><piece index>
    // Used to propagate piece availability without resending
    // the whole bitfield.
    Have = 4,
    // Tells the peer: "Here's every piece I have."
    // A bitmap where bit i equals 1 means you have piece i.
    // Sent immediately after the handshake (if you have any pieces).
    // Only sent once, right after handshake; later changes use have.
    Bitfield = 5,
    // Tells the peer: "Send me a block of piece N."
    // Format: <len=13><id=6><index><begin><length>
    // length is almost always 16 KiB (16384 bytes).
    // You typically pipeline several requests to keep the pipe full.
    Request = 6,
    // The actual data response to a request.
    // Format: <len=9+X><id=7><index><begin><block data>
    // `block data` is the raw bytes for that piece offset.
    // This is the only message carrying actual file content.
    Piece = 7,
    // Tells the peer: "Cancel my earlier request for this block."
    // Format identical to request: <index><begin><length>
    // Sent when you got the block elsewhere (e.g., from another peer)
    // or hit endgame. Helps avoid wasted bandwidth; peers may ignore it.
    // Endgame mode: when a download is almost complete, there's
    // a tendency for the last few pieces to all be downloaded off
    // a single slow connection, taking a very long time. To make
    // sure the last few pieces come in quickly, once requests for all
    // pieces a given downloader doesn't have yet are currently pending,
    // it sends requests for everything to everyone it's downloading from.
    // To keep this from becoming horribly inefficient, it sends cancels
    // to everyone else every time a piece arrives.
    Cancel = 8,
}

impl TryFrom<u8> for MessageType {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        use MessageType::*;
        match value {
            0 => Ok(Choke),
            1 => Ok(Unchoke),
            2 => Ok(Interested),
            3 => Ok(NotInterested),
            4 => Ok(Have),
            5 => Ok(Bitfield),
            6 => Ok(Request),
            7 => Ok(Piece),
            8 => Ok(Cancel),
            _ => Err(Error::new(ErrorKind::InvalidData, "Invalid message type")),
        }
    }
}

const MAX: usize = 1 << 16;

// Message format: <length (4 bytes)><type (1 byte)><payload>.
pub struct MessageFramer;

impl Decoder for MessageFramer {
    type Item = Message;
    type Error = Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.len() < 4 {
            // Not enough data to read message length.
            return Ok(None);
        }
        // Read message length.
        let mut length_bytes = [0u8; 4];
        length_bytes.copy_from_slice(&src[..4]);
        let length = u32::from_be_bytes(length_bytes) as usize;
        if length == 0 {
            // This is a keep-alive message which should be discarded.
            src.advance(4);
            // Try again in case buffer has more messages.
            return self.decode(src);
        }
        if src.len() < 5 {
            // Not enough data to read message type.
            return Ok(None);
        }
        // Check that the length is not too large to avoid a DOS
        // attack where the server runs out of memory.
        if length > MAX {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("frame of length {} is too large", length),
            ));
        }
        if src.len() < 4 + length {
            // The full string has not yet arrived.
            //
            // We reserve more space in the buffer. This is not strictly
            // necessary, but is a good idea performance-wise.
            src.reserve(4 + length - src.len());
            // We inform the `Framed` that we need more bytes to form the next
            // frame.
            return Ok(None);
        }
        // Use advance to modify `src` such that it no longer contains
        // this frame.
        let typ = src[4].try_into()?;
        // First byte is the message type.
        let payload = if length > 1 {
            src[5..4 + length].to_vec()
        } else {
            Vec::new()
        };
        src.advance(4 + length);
        Ok(Some(Message { typ, payload }))
    }
}

impl Encoder<Message> for MessageFramer {
    type Error = Error;

    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
        // Don't send a message if it is longer than
        // the other end will accept.
        // "+1" is the message type.
        if item.payload.len() + 1 > MAX {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("frame of length {} is too large", item.payload.len() + 1),
            ));
        }
        // Convert the length into a byte array.
        let length_bytes = u32::to_be_bytes(item.payload.len() as u32 + 1);
        // Reserve space in the buffer.
        dst.reserve(4 + 1 + item.payload.len());
        // Write the length, tag and string to the buffer.
        dst.extend_from_slice(&length_bytes);
        dst.put_u8(item.typ as u8);
        dst.extend_from_slice(&item.payload);
        Ok(())
    }
}

// packs piece index and block index into a single `u64`
fn to_block_key(piece_i: u32, block_i: u32) -> u64 {
    ((piece_i as u64) << 32) | (block_i as u64 & 0xFFFF_FFFF)
}

// unpacks piece index and block index from a single `u64`
#[allow(dead_code)]
fn from_block_key(key: u64) -> (u32, u32) {
    ((key >> 32) as u32, key as u32)
}
