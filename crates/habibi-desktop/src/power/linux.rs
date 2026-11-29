//! logind on the system bus: `Manager.PrepareForSleep(bool)` and the current
//! session's `Lock` / `Unlock` signals. Without logind (or a system bus)
//! nothing is delivered and capture simply never pauses.

use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};

use zbus::export::futures_core::Stream;
use zbus::{Connection, Message, Proxy};

use super::{PowerCallback, PowerEvent};

const DESTINATION: &str = "org.freedesktop.login1";

/// Deliver every signal that is ready. A stream that ends is dropped.
fn drain<S: Stream<Item = Message>>(
    mut stream: Pin<&mut Option<S>>,
    context: &mut Context<'_>,
    mut deliver: impl FnMut(Message),
) {
    while let Some(signals) = stream.as_mut().as_pin_mut() {
        match signals.poll_next(context) {
            Poll::Ready(Some(message)) => deliver(message),
            Poll::Ready(None) => stream.set(None),
            Poll::Pending => return,
        }
    }
}

async fn events(connection: &Connection, callback: &PowerCallback) -> zbus::Result<()> {
    let manager =
        Proxy::new(connection, DESTINATION, "/org/freedesktop/login1", "org.freedesktop.login1.Manager").await?;
    let session =
        Proxy::new(connection, DESTINATION, "/org/freedesktop/login1/session/auto", "org.freedesktop.login1.Session")
            .await?;
    // Each signal is independent: one that cannot be subscribed to does not
    // stop the others.
    let mut sleep = pin!(manager.receive_signal("PrepareForSleep").await.ok());
    let mut lock = pin!(session.receive_signal("Lock").await.ok());
    let mut unlock = pin!(session.receive_signal("Unlock").await.ok());
    poll_fn(|context| {
        drain(sleep.as_mut(), context, |message| {
            if let Ok(starting) = message.body().deserialize::<bool>() {
                callback(if starting { PowerEvent::WillSleep } else { PowerEvent::DidWake });
            }
        });
        drain(lock.as_mut(), context, |_| callback(PowerEvent::SessionResigned));
        drain(unlock.as_mut(), context, |_| callback(PowerEvent::SessionActivated));
        if sleep.is_none() && lock.is_none() && unlock.is_none() { Poll::Ready(()) } else { Poll::Pending }
    })
    .await;
    Ok(())
}

pub fn watch(callback: PowerCallback) {
    // zbus has no blocking API; this thread runs the connection and waits on
    // all three signals.
    std::thread::spawn(move || {
        zbus::block_on(async {
            let Ok(connection) = Connection::system().await else {
                tracing::debug!("no system bus; sleep and lock events are unavailable");
                return;
            };
            let _ = events(&connection, &callback).await;
        });
    });
}
