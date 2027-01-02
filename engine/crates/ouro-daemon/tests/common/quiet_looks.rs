//! A chat's model whose second looks (ouroboros#4111) find nothing, for tests that are about the
//! turns before them: the looks still run, and the model under test hears of none.

use ouro_core::{
    CancelToken, Message, ModelError, ModelExecutor, ModelRequest, ModelStream, NotYet,
};
use ouro_daemon::{Daemon, SyntheticModel};
use ouro_mind::LaneName;
use ouro_sense_host::config::SenseBinding;
use ouro_sense_host::host::Host;
use std::sync::Arc;

pub(crate) struct QuietLooks(pub Arc<dyn ModelExecutor>);

/// Whether `message` ends in a second look.
pub(crate) fn is_look(message: &Message) -> bool {
    message.content.last().is_some_and(|b| {
        matches!(b, ouro_core::ContentBlock::Text { text, .. } if ouro_core::waiting::is_look(text))
    })
}

/// Whether `request` is a second look's, also once something else joined it.
pub(crate) fn holds_look(request: &ModelRequest) -> bool {
    (request.messages.last()).is_some_and(|m| m.text().contains(ouro_core::waiting::LOOK_AGAIN))
}

impl ModelExecutor for QuietLooks {
    fn not_yet(&self) -> Option<NotYet> {
        self.0.not_yet()
    }

    fn stopped(&self) -> bool {
        self.0.stopped()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        // One that opens with a look and that no message joined.
        match request.messages.last().is_some_and(is_look) {
            true => SyntheticModel.complete(request, cancel),
            false => self.0.complete(request, cancel),
        }
    }
}

/// [`ouro_daemon::build_sense_host`], with a model whose second looks find nothing.
pub(crate) fn build_sense_host(
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    extra: Vec<SenseBinding>,
) -> ouro_daemon::Result<Host> {
    ouro_daemon::build_sense_host(daemon, Arc::new(QuietLooks(model)), lane, extra)
}
