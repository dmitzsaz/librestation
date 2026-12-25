//! What a request asks for, once the model has chosen the operation and its
//! values. The operation itself is an `Intent`.
use super::{clock::Clock, device, forecast::Period, lighting::Setting, lights::Room, music};

#[derive(Debug, PartialEq)]
pub(super) enum Target {
    /// The operation says it all: "пауза", "погромче", "включи подсветку".
    Plain,
    /// A question about a room, or about the alarms of a day.
    Answer(Room, Option<Period>),
    Lights(Room),
    Lighting(Setting),
    Playback(music::Request),
    /// `None` if several devices fit.
    Device(Option<device::Order>),
    Clock(Clock),
    Level(u8),
    /// A step from the current volume.
    LevelBy(i8),
}
