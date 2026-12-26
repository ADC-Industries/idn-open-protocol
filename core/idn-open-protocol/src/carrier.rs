//! What the QUIC carriers of media have in common: plain QUIC (`quic`), secure QUIC
//! (`squic`) and the IDN link (`link`). Each has its own handshake, stream openings and
//! windows; one set of rules is here:
//!
//! - [`Places`], [`admit`], [`open`]: how many connections are held, in all and from one
//!   address, and who goes when there is no room.
//! - [`Backlog`]: what waits to be written, and when a message is skipped instead. Pictures
//!   and sound are each judged by their own backlog.
//! - [`Writer`] and [`MediaQueue`]: messages written to a stream (§2.3.2), pictures leaving
//!   the room to waiting sound.
//! - [`read_message`]: a message read from a stream and checked.

mod backlog;
mod places;
mod queue;
mod read;
#[cfg(test)]
pub(crate) mod testing;

pub(crate) use backlog::{Backlog, Kind, message_len, pictures_limit};
pub(crate) use places::{Place, PlaceRules, Places, admit, open};
pub(crate) use queue::{MediaQueue, Writer, write_framed, write_message};
pub(crate) use read::{read_len, read_length, read_message, read_rest};
