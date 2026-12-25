//! Keeps pages whose client left early out of the log.
//!
//! When a client ends its request before the page is complete, as a browser does on the next click,
//! Treat cancels the render. React then reports the end to each part of the page that still waited,
//! and Treat logs that like an error of the page (`treat.render: error <digest>: …` at the target
//! `treat::js`). [`Disconnects`] drops those records and no others: the error of a cancelled render
//! is one that Treat makes itself, in `treat:host`, with a text of its own. A render that fails
//! ends with its own error instead, and that stays in the log.

use std::fmt::{Debug, Write as _};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// The errors of a render that nobody reads any more: it was cancelled, or it wrote before the
/// cancel arrived.
const ENDED: [&str; 2] = ["Treat invocation finished", "Treat output closed"];

/// Drops the log records of renders that ended because their client left.
pub struct Disconnects;

impl<S: Subscriber> Layer<S> for Disconnects {
    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
        let metadata = event.metadata();
        if metadata.target() != "treat::js" || *metadata.level() != Level::ERROR {
            return true;
        }
        let mut message = Message::default();
        event.record(&mut message);
        !of_ended_render(&message.0)
    }
}

/// The message of an event.
#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

/// Whether `message` reports the end of a cancelled render: the error, then the line of
/// `treat:host` that made it.
fn of_ended_render(message: &str) -> bool {
    let Some((_digest, error)) = message
        .strip_prefix("treat.render: error ")
        .and_then(|rest| rest.split_once(": "))
    else {
        return false;
    };
    let Some((mut text, stack)) = error.split_once('\n') else {
        return false;
    };
    // The error of a write becomes the text of another error when the render ends with it.
    while let Some(inner) = text.strip_prefix("Error: ") {
        text = inner;
    }
    let made_at = stack.lines().next().unwrap_or_default();
    ENDED.contains(&text) && made_at.contains("([treat:host]:")
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    use super::Disconnects;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_renders_that_ended_with_their_client_stay_out_of_the_log() {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish()
            .with(Disconnects);
        let host = "\n      at finish ([treat:host]:191:22)";
        tracing::subscriber::with_default(subscriber, || {
            let js = |text: &str| tracing::error!(target: "treat::js", "treat.render: error 73acdb93f69800ee: {text}");
            js(&format!("Error: Treat invocation finished{host}"));
            js(&format!("Error: Error: Treat output closed{host}"));

            js(&format!("Error: kept 1, a failed render{host}"));
            js("Error: Treat invocation finished\n      at kept2 (/dist/rsc/index.js:1:2)");
            js(
                "TypeError: kept 3\n      at Page (/dist/rsc/index.js:1:2)\n      at finish ([treat:host]:191:22)",
            );
            tracing::error!(target: "treat::js", "kept 4: Error: Treat invocation finished{host}");
            tracing::error!(
                "kept 5: treat.render: error 1: Error: Treat invocation finished{host}"
            );
        });
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches(" ERROR ").count(), 5, "{log}");
        for kept in ["kept 1", "kept2", "kept 3", "kept 4", "kept 5"] {
            assert!(log.contains(kept), "{kept}: {log}");
        }
    }
}
