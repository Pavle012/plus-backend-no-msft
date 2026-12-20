use std::{
	collections::HashSet,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use axum::extract::ws::{Message, Utf8Bytes};
use futures::{Sink, SinkExt as _};
use tokio::sync::mpsc::{
	UnboundedReceiver, UnboundedSender, error::SendError, unbounded_channel,
};
#[cfg(test)]
use tokio::sync::mpsc::error::TryRecvError;
use tracing::error;
use uuid::Uuid;

use super::structs::ClientBoundPacket;

/// Packets written to the socket before one flush.
const MAX_BATCH: usize = 64;

/// Kept small, as every connection sets aside room for 32 of them.
#[derive(Debug)]
pub enum Outbound {
	Packet(Box<ClientBoundPacket>),
	Serialized {
		json: Arc<Utf8Bytes>,
		#[cfg(test)]
		packet: Box<ClientBoundPacket>,
	},
}

#[derive(Debug, Clone)]
pub struct PacketSender(UnboundedSender<Outbound>);

#[derive(Debug)]
pub struct PacketReceiver(UnboundedReceiver<Outbound>);

pub fn packet_channel() -> (PacketSender, PacketReceiver) {
	let (tx, rx) = unbounded_channel();
	(PacketSender(tx), PacketReceiver(rx))
}

impl PacketSender {
	pub fn send(&self, packet: ClientBoundPacket) -> Result<(), SendError<Box<ClientBoundPacket>>> {
		match self.0.send(Outbound::Packet(Box::new(packet))) {
			Err(SendError(Outbound::Packet(packet))) => Err(SendError(packet)),
			_ => Ok(()),
		}
	}

	pub async fn closed(&self) {
		self.0.closed().await;
	}

	pub fn is_closed(&self) -> bool {
		self.0.is_closed()
	}
}

impl PacketReceiver {
	pub async fn recv(&mut self) -> Option<Outbound> {
		self.0.recv().await
	}

	pub fn len(&self) -> usize {
		self.0.len()
	}

	#[cfg(test)]
	pub fn close(&mut self) {
		self.0.close();
	}

	#[cfg(test)]
	pub fn try_recv(&mut self) -> Result<ClientBoundPacket, TryRecvError> {
		self.0.try_recv().map(|outbound| match outbound {
			Outbound::Packet(packet) | Outbound::Serialized { packet, .. } => *packet,
		})
	}
}

fn serialized(packet: &ClientBoundPacket) -> Option<Utf8Bytes> {
	serde_json::to_string(packet)
		.map(Utf8Bytes::from)
		.inspect_err(|error| error!("Unable to serialize a packet: {error}"))
		.ok()
}

/// One packet for many sockets, serialized only once.
pub struct Broadcast<F> {
	make_packet: F,
	json: Option<Arc<Utf8Bytes>>,
}

impl<F: FnMut() -> ClientBoundPacket> Broadcast<F> {
	pub fn new(make_packet: F) -> Self {
		Self {
			make_packet,
			json: None,
		}
	}

	pub fn send(&mut self, tx: &PacketSender) {
		let json = match &self.json {
			Some(json) => json.clone(),
			None => match serialized(&(self.make_packet)()) {
				Some(json) => self.json.insert(Arc::new(json)).clone(),
				None => return,
			},
		};
		let _ = tx.0.send(Outbound::Serialized {
			json,
			#[cfg(test)]
			packet: Box::new((self.make_packet)()),
		});
	}
}

/// Writes `first` and whatever else is already queued, then flushes once.
/// Receipts are confirmed only after the flush.
pub async fn write_queued<S>(
	socket: &mut S,
	first: Outbound,
	rx: &mut PacketReceiver,
) -> Result<(), axum::Error>
where
	S: Sink<Message, Error = axum::Error> + Unpin,
{
	let mut receipts = Vec::new();
	let mut next = Some(first);
	let mut written = 0;
	while let Some(outbound) = next {
		let json = match outbound {
			Outbound::Serialized { json, .. } => Some((*json).clone()),
			Outbound::Packet(mut packet) => {
				let receipt = packet.take_write_receipt();
				let json = serialized(&packet);
				if json.is_some() {
					receipts.push(receipt);
				}
				json
			}
		};
		if let Some(json) = json {
			socket.feed(Message::Text(json)).await?;
		}
		written += 1;
		next = if written < MAX_BATCH {
			rx.0.try_recv().ok()
		} else {
			None
		};
	}
	socket.flush().await?;
	for receipt in receipts {
		receipt.confirm();
	}
	Ok(())
}

/// The players a connection watches. Shared, so a subscription change does not
/// need the lock over every connection.
#[derive(Debug, Clone, Default)]
pub struct Subscriptions(Arc<Mutex<HashSet<Uuid>>>);

impl Subscriptions {
	pub fn lock(&self) -> MutexGuard<'_, HashSet<Uuid>> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

impl FromIterator<Uuid> for Subscriptions {
	fn from_iter<I: IntoIterator<Item = Uuid>>(players: I) -> Self {
		Self(Arc::new(Mutex::new(players.into_iter().collect())))
	}
}

#[cfg(test)]
mod tests {
	use std::{
		pin::Pin,
		task::{Context, Poll},
	};

	use tokio::sync::oneshot::{self, error::TryRecvError};

	use super::*;
	use crate::api::v0::websocket::structs::WriteReceipt;

	#[derive(Default)]
	struct Socket {
		fails: bool,
		fed: usize,
		flushes: usize,
	}

	impl Sink<Message> for Socket {
		type Error = axum::Error;

		fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
			Poll::Ready(Ok(()))
		}

		fn start_send(mut self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
			self.fed += 1;
			Ok(())
		}

		fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
			self.flushes += 1;
			Poll::Ready(if self.fails { Err(axum::Error::new("gone")) } else { Ok(()) })
		}

		fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
			Poll::Ready(Ok(()))
		}
	}

	fn discovery() -> (ClientBoundPacket, oneshot::Receiver<()>) {
		let (tx, rx) = oneshot::channel();
		let written = WriteReceipt::on_settled(move |written| {
			if written {
				let _ = tx.send(());
			}
		});
		let packet = ClientBoundPacket::BonusDiscovered {
			bonus_id: 1,
			name: "Night Watch".to_owned(),
			cosmetic_ids: vec![10, 41],
			written,
		};
		(packet, rx)
	}

	#[tokio::test]
	async fn queued_packets_share_a_flush_that_settles_their_receipts() {
		for fails in [false, true] {
			let (tx, mut rx) = packet_channel();
			let (packet, mut receipt) = discovery();
			let _ = tx.send(packet);
			let mut broadcast = Broadcast::new(|| ClientBoundPacket::PlayerEmoteStopped {
				player: Uuid::nil(),
			});
			broadcast.send(&tx);
			broadcast.send(&tx);

			let mut socket = Socket { fails, ..Default::default() };
			let first = rx.recv().await.expect("three packets are queued");
			let written = write_queued(&mut socket, first, &mut rx).await;
			assert_eq!((written.is_err(), socket.fed, socket.flushes), (fails, 3, 1));
			let settled = receipt.try_recv();
			assert_eq!(settled, if fails { Err(TryRecvError::Closed) } else { Ok(()) });
		}
	}
}
