use std::{collections::VecDeque, io, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use futures::{Stream, StreamExt as _};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, timeout};

const PING_EVERY: Duration = Duration::from_secs(20);
/// Silent for this many pings, 60 seconds in all, and the client is gone.
const MAX_UNANSWERED: u32 = 2;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages held while a connection is set up. Past this they wait in the socket.
const MAX_QUEUED: usize = 32;

#[derive(Debug)]
pub(super) enum Incoming {
	Message(Result<Message, axum::Error>),
	PingDue,
	Closed,
}

/// Reads a client's socket, and notices when the client is no longer there.
#[derive(Debug)]
pub(super) struct Inbox {
	queued: VecDeque<Message>,
	pings: Interval,
	unanswered: u32,
}

impl Inbox {
	pub(super) fn new() -> Self {
		let mut pings = interval_at(Instant::now() + PING_EVERY, PING_EVERY);
		pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
		Self {
			queued: VecDeque::new(),
			pings,
			unanswered: 0,
		}
	}

	/// Cancel safe. Reads before it looks at the clock, so answers that arrived
	/// during a slow request still count.
	pub(super) async fn next<S>(&mut self, socket: &mut S) -> Incoming
	where
		S: Stream<Item = Result<Message, axum::Error>> + Unpin,
	{
		if let Some(message) = self.queued.pop_front() {
			return Incoming::Message(Ok(message));
		}
		tokio::select! {
			biased;
			message = socket.next() => {
				self.unanswered = 0;
				message.map_or(Incoming::Closed, Incoming::Message)
			}
			_ = self.pings.tick() => Incoming::PingDue,
		}
	}

	/// Whether the client is still there as far as anyone can tell.
	pub(super) async fn ping(&mut self, socket: &mut WebSocket) -> bool {
		self.expects_answer() && send(socket, Message::Ping(Vec::new().into())).await.is_ok()
	}

	fn expects_answer(&mut self) -> bool {
		self.unanswered += 1;
		self.unanswered <= MAX_UNANSWERED
	}

	/// Runs `work` while still reading the socket, so pings get answered.
	/// `None` as soon as the client leaves, without waiting for `work`.
	pub(super) async fn unless_closed<S, T>(
		&mut self,
		socket: &mut S,
		work: impl Future<Output = T>,
	) -> Option<T>
	where
		S: Stream<Item = Result<Message, axum::Error>> + Unpin,
	{
		tokio::pin!(work);
		loop {
			tokio::select! {
				done = &mut work => return Some(done),
				message = socket.next(), if self.queued.len() < MAX_QUEUED => match message {
					Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
					None | Some(Err(_) | Ok(Message::Close(_))) => return None,
					Some(Ok(message)) => self.queued.push_back(message),
				}
			}
		}
	}
}

/// A client that stops reading would otherwise hold its connection forever.
pub(super) async fn send(socket: &mut WebSocket, message: Message) -> Result<(), axum::Error> {
	timeout(WRITE_TIMEOUT, socket.send(message))
		.await
		.unwrap_or_else(|_| Err(axum::Error::new(io::Error::from(io::ErrorKind::TimedOut))))
}

#[cfg(test)]
mod tests {
	use std::future::{pending, ready};

	use futures::stream;

	use super::*;

	fn text(text: &str) -> Result<Message, axum::Error> {
		Ok(Message::Text(text.into()))
	}

	#[tokio::test]
	async fn setup_is_dropped_when_the_client_leaves() {
		let mut socket = stream::iter([text("early")]);
		let left = Inbox::new()
			.unless_closed(&mut socket, pending::<()>())
			.await;
		assert_eq!(left, None);

		let mut socket = stream::iter([Ok(Message::Close(None))]).chain(stream::pending());
		let left = Inbox::new()
			.unless_closed(&mut socket, pending::<()>())
			.await;
		assert_eq!(left, None);
	}

	#[tokio::test]
	async fn messages_sent_during_setup_are_handled_after_it_in_order() {
		let mut inbox = Inbox::new();
		let mut socket =
			stream::iter([text("a"), Ok(Message::Ping(Vec::new().into())), text("b")])
				.chain(stream::pending());
		let setup = async {
			for _ in 0..10 {
				tokio::task::yield_now().await;
			}
		};
		assert_eq!(inbox.unless_closed(&mut socket, setup).await, Some(()));
		for expected in ["a", "b"] {
			let Incoming::Message(Ok(Message::Text(text))) = inbox.next(&mut socket).await
			else {
				panic!("expected {expected}");
			};
			assert_eq!(text.as_str(), expected);
		}
	}

	#[tokio::test]
	async fn a_flood_during_setup_is_not_buffered_without_limit() {
		let mut inbox = Inbox::new();
		let mut socket = stream::repeat_with(|| text("spam"));
		let setup = async {
			for _ in 0..1000 {
				tokio::task::yield_now().await;
			}
		};
		assert_eq!(inbox.unless_closed(&mut socket, setup).await, Some(()));
		assert!(inbox.queued.len() <= MAX_QUEUED);
	}

	#[tokio::test]
	async fn only_silence_expires_a_client() {
		let mut inbox = Inbox::new();
		assert!(inbox.expects_answer());
		assert!(inbox.expects_answer());
		inbox
			.next(&mut stream::once(ready(Ok(Message::Pong(Vec::new().into())))))
			.await;
		assert!(inbox.expects_answer());
		assert!(inbox.expects_answer());
		assert!(!inbox.expects_answer());
	}
}
