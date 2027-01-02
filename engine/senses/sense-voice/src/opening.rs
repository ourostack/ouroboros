//! The first words of a call. Whoever picks up hangs up on silence, and a turn takes seconds to
//! write its first reply, so those words never wait for one: the agent gives them when it asks
//! for a call, and a call to the agent is answered with its name. The sense says them itself, and
//! the turn starts with what the other person says back.

use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde_json::Value;
use std::time::{Duration, Instant};

/// How long someone the agent called gets to say hello before it speaks anyway. Chosen by the
/// agent on issue 5606 on 2026-12-31; fairly sure: people who answer say something within a second.
pub(crate) const HELLO_WAIT: Duration = Duration::from_millis(1_500);
/// How long they have to stay quiet after they stop before the opening starts, on top of the half
/// second the model takes to hear that they stopped. It lets a greeting have a pause in it. Chosen
/// by the agent on issue 5606 on 2026-12-31; a guess, to be heard on real calls.
pub(crate) const PAUSE: Duration = Duration::from_millis(300);
/// How long the opening can wait, once they've stopped, to hear whether a recording answered.
/// Chosen by the agent on issue 6576 on 2027-01-02; fairly sure: on 105 trials the model said so
/// within 0.9 s of it 104 times, and a person who waits longer wonders whether anyone is there.
pub(crate) const LOOK_WAIT: Duration = Duration::from_secs(1);
/// First words that end sooner than this are a person's "Hello?", and answered without that wait. It
/// includes the half second the model takes to hear that they stopped. Chosen by the agent on issue
/// 6576 on 2027-01-02; fairly sure: a recording's first sentence lasts longer.
const A_HELLO: Duration = Duration::from_millis(1_500);
/// How long they can say nothing after the opening before the agent is told. Chosen by the agent on
/// issue 5606 on 2026-12-31; a guess.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(6);

/// How long the opening can wait for them to stop talking, or for Twilio to say it has played.
/// Noise the model never hears the end of, or a lost mark, must not keep the call from the agent.
/// Chosen by the agent on issue 5606 on 2026-12-31; fairly sure: no greeting or opening is as long.
pub(crate) const LIMIT: Duration = Duration::from_secs(30);

/// `Hi, this is <Name>.` for the agent `agent_id`.
pub fn greeting(agent_id: &str) -> String {
    format!("Hi, this is {}.", name_of(agent_id))
}

/// What the agent `agent_id` calls itself on the phone.
pub(crate) fn name_of(agent_id: &str) -> String {
    let name: Vec<String> = agent_id
        .split(['-', '_', ' '])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut letters = word.chars();
            let first = letters.next().into_iter().flat_map(char::to_uppercase);
            first.chain(letters).collect()
        })
        .collect();
    name.join(" ")
}

/// Someone the agent called, and why.
pub(crate) struct Called {
    pub to: String,
    pub purpose: Option<String>,
}

enum State {
    /// Not said yet. It is said at this time, or once they've stopped talking.
    Waiting(Option<Instant>),
    Playing(Instant),
    /// They've heard it all, or it couldn't be said.
    Over {
        at: Instant,
        said: bool,
    },
}

/// What the call has to do now.
pub(crate) enum Due {
    Say(String),
    /// Hand this to the agent; the opening is behind it.
    Tell(Box<InboundParams>),
}

pub(crate) struct Opening {
    text: String,
    called: Option<Called>,
    state: State,
    /// When they stopped talking, or the call connected if they haven't.
    quiet_since: Instant,
    /// What they're saying now, as the model's item.
    talking: Option<String>,
    /// When they began to say it.
    began: Instant,
    /// The item whose sound the model is asked about: see [`Self::stops`].
    looking: Option<String>,
    /// What they began to say before the opening. It can be written down after it has started.
    hello: Vec<String>,
    /// The message that says the call connected, held until there is an answer to go with it.
    connected: Option<InboundParams>,
    before: Vec<InboundParams>,
    answer: Vec<InboundParams>,
    /// They answered, and it couldn't be written down.
    unclear: bool,
}

impl Opening {
    pub fn new(text: String, called: Option<Called>) -> Self {
        Self {
            text,
            called,
            state: State::Waiting(None),
            quiet_since: Instant::now(),
            talking: None,
            began: Instant::now(),
            looking: None,
            hello: vec![],
            connected: None,
            before: vec![],
            answer: vec![],
            unclear: false,
        }
    }

    /// Holds a message for the agent until the opening is over. The first is the one that says the
    /// call connected: from then on they can hear us.
    pub fn hold(&mut self, message: InboundParams) {
        let item = message.transport_meta["item_id"].as_str();
        if self.connected.is_none() {
            let now = Instant::now();
            self.quiet_since = now;
            self.connected = Some(message);
            if self.talking.is_none() {
                let wait = self.called.as_ref().map_or(Duration::ZERO, |_| HELLO_WAIT);
                self.state = State::Waiting(Some(now + wait));
            }
        } else if item.is_some_and(|item| self.is_hello(item)) {
            self.before.push(message);
        } else {
            self.answer.push(message);
        }
    }

    /// The message held says that the call connected, and the host has had it already. What is told
    /// later goes as `key`: under the same one again, the host would drop it.
    pub fn told_already(&mut self, key: String) {
        if let Some(connected) = &mut self.connected {
            connected.idempotency_key = key;
        }
    }

    /// They started talking. True while the opening plays: it is heard out, and what they say
    /// meanwhile is their answer.
    pub fn talks(&mut self, item: &str) -> bool {
        self.talking = Some(item.into());
        self.began = Instant::now();
        if let State::Waiting(due) = &mut self.state {
            *due = None;
            self.hello.push(item.into());
        }
        matches!(self.state, State::Playing(_))
    }

    /// They stopped talking. Returns whether to ask the model if it was a recording, when it `can`
    /// say: the opening then waits for [`Self::looked`].
    pub fn stops(&mut self, can: bool) -> bool {
        let item = self.talking.take();
        self.quiet_since = Instant::now();
        let long = self.hello.len() > 1 || self.began.elapsed() > A_HELLO;
        if let State::Waiting(due) = &mut self.state
            && self.connected.is_some()
        {
            self.looking = item.filter(|_| can && self.called.is_some() && long);
            let wait = self.looking.as_ref().map_or(PAUSE, |_| LOOK_WAIT);
            *due = Some(self.quiet_since + wait);
            return self.looking.is_some();
        }
        false
    }

    /// The model has said whether `item` was a `recording`. Returns whether the opening is to stay
    /// unsaid, because nobody is there to hear it.
    pub fn looked(&mut self, item: &str, recording: bool) -> bool {
        let State::Waiting(due) = &mut self.state else {
            return false;
        };
        if self.looking.as_deref() == Some(item) && self.talking.is_none() {
            *due = Some(self.quiet_since + PAUSE);
        }
        recording
    }

    /// Whether they began to say `item` before the opening, which answers it.
    fn is_hello(&self, item: &str) -> bool {
        self.hello.iter().any(|hello| hello == item)
    }

    /// What they said as `item` couldn't be written down. The agent hears so if it was their
    /// answer.
    pub fn unclear(&mut self, item: &str) {
        self.unclear |= !self.is_hello(item);
    }

    /// How long they have waited for a word.
    pub fn waited(&self) -> Duration {
        self.quiet_since.elapsed()
    }

    /// The opening ended. Returns what they're in the middle of saying.
    pub fn over(&mut self, said: bool) -> Option<&str> {
        let at = Instant::now();
        self.state = State::Over { at, said };
        self.talking.as_deref()
    }

    /// Whether they heard it, once it is over.
    pub fn is_over(&self) -> Option<bool> {
        match self.state {
            State::Over { said, .. } => Some(said),
            State::Waiting(_) | State::Playing(_) => None,
        }
    }

    pub fn due(&mut self) -> Option<Due> {
        match self.state {
            State::Waiting(Some(at)) if at <= Instant::now() => {
                self.state = State::Playing(Instant::now());
                return Some(Due::Say(self.text.clone()));
            }
            State::Waiting(None) if self.connected.is_some() && self.waited() > LIMIT => {
                let _ = self.over(false);
            }
            State::Playing(since) if since.elapsed() > LIMIT => {
                let _ = self.over(true);
            }
            State::Waiting(_) | State::Playing(_) => {}
            State::Over { at, said } => {
                let silent = at.max(self.quiet_since).elapsed() > ANSWER_WAIT;
                let tell = !said
                    || self.unclear
                    || !self.answer.is_empty()
                    || (silent && self.talking.is_none());
                let message = tell.then(|| self.connected.take()).flatten()?;
                return Some(Due::Tell(Box::new(self.told(message, said, None))));
            }
        }
        None
    }

    /// The call ended before the agent was told of it, because they `hung_up` or because we did.
    pub fn ended(&mut self, hung_up: bool) -> Option<InboundParams> {
        let connected = self.connected.take()?;
        let said = matches!(self.state, State::Over { said: true, .. });
        let why = match hung_up {
            true => " They've hung up, so nobody hears a reply.",
            false => " The line has ended, so nobody hears a reply.",
        };
        Some(self.told(connected, said, Some(why)))
    }

    /// The call as the agent first hears of it: who it is with, what was said, and their answer. It
    /// goes out as the answer's own message, or as the connected one if there is no answer.
    fn told(&mut self, connected: InboundParams, said: bool, gone: Option<&str>) -> InboundParams {
        let opening = &self.text;
        let hello = self.before.iter().flat_map(|m| &m.content_blocks);
        let hello: Vec<&str> = hello
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let who = match &self.called {
            Some(called) => format!(": you called {} and they picked up", called.to),
            None => String::new(),
        };
        let they = match hello.is_empty() {
            true => String::new(),
            false => format!(" They said: \"{}\"", hello.join(" ")),
        };
        let we = match said {
            true => format!(" You've said: \"{opening}\""),
            false => format!(" They haven't heard all of your opening: \"{opening}\""),
        };
        let now = match (gone, said) {
            (Some(why), _) => why,
            (_, false) => " Speak now: say who you are and why.",
            _ if self.unclear => {
                " They answered, but it couldn't be made out. What to say to that is up to you."
            }
            _ if self.answer.is_empty() => " They've said nothing since.",
            _ => " Go on from what they say.",
        };
        let purpose = self.called.as_ref().and_then(|c| c.purpose.as_deref());
        let why = purpose.map_or(String::new(), |p| format!(" You called to: {p}"));
        // A call to the agent has one caller, and nobody is there to tell once it's over.
        let anew = match (&self.called, gone) {
            (Some(_), None) => {
                " Anyone new who comes on after a menu, a hold or a transfer hasn't heard you: start with \"Hi, I'm [name]'s digital assistant\", with the name of the person you work for."
            }
            _ => "",
        };
        let mut told = connected;
        told.content_blocks = vec![ContentBlock::Text {
            text: format!("[call connected{who}.{they}{we}{now}{anew}{why}]"),
        }];
        let answer = std::mem::take(&mut self.answer);
        if let Some(first) = answer.first() {
            told.idempotency_key.clone_from(&first.idempotency_key);
            told.sent_at = first.sent_at;
            if let (Value::Object(all), Value::Object(own)) =
                (&mut told.transport_meta, &first.transport_meta)
            {
                all.extend(own.clone());
            }
        }
        let theirs = answer.into_iter().flat_map(|m| m.content_blocks);
        told.content_blocks.extend(theirs);
        told
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::is_opening;

    #[test]
    fn a_person_waits_no_longer_than_it_takes_to_hear_that_they_are_one() {
        let sam = Called {
            to: "Sam".into(),
            purpose: None,
        };
        let mut opening = Opening::new("Hi!".into(), Some(sam));
        let connected = serde_json::json!({"idempotency_key": "k", "transport": "voice", "sent_at": 0,
            "conversation_id": "c", "sender_external_id": "+15550142", "content_blocks": []});
        opening.hold(serde_json::from_value(connected).unwrap());
        // The second thing they say is asked about however short it is.
        opening.talks("a");
        opening.talks("b");
        assert!(opening.stops(true));
        let due = |opening: &Opening| match opening.state {
            State::Waiting(Some(at)) => at - opening.quiet_since,
            _ => panic!("it isn't waiting"),
        };
        assert_eq!(due(&opening), LOOK_WAIT);
        assert!(!opening.looked("a", false));
        assert_eq!(due(&opening), LOOK_WAIT);
        assert!(!opening.looked("b", false));
        assert_eq!(due(&opening), PAUSE);
    }

    #[test]
    fn a_call_is_answered_with_the_agents_name() {
        assert_eq!(greeting("assistant"), "Hi, this is Assistant.");
        assert_eq!(greeting("night-desk_two"), "Hi, this is Night Desk Two.");
        assert!(is_opening("open:CA1", "CA1"));
    }
}
