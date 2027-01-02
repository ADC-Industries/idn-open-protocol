//! IDN's sound engine.
//!
//! - **One timeline** ([`time`]): every sample has a number, its place on the site's
//!   sample timeline. Sound is exchanged as a first number and samples, with an
//!   [`time::Account`] of where it was taken and what has been added to it since.
//! - **One buffer** ([`ring`]): a ring indexed by sample number. One side writes, the
//!   others read, without a lock. The ring knows which samples have arrived.
//! - **One decision** ([`delay`]): a sample is heard at its time plus the path's delay,
//!   and that delay is what is known, plus what the network's jitter has taught, plus a
//!   small safety ([`safety`]): a share of what the path itself takes, and never less than a fixed least.
//! - **One delay for what belongs together** ([`group`]): the sound and pictures of a
//!   source, of a program or of a wall of screens are heard and shown at the same
//!   moment. [`together`]: a received source's, wherever it is shown.
//! - **One converter for foreign edges** ([`convert`]): equipment that is not on the site
//!   clock has its rate and its drift evened out in one step, with a delay that is exact
//!   and stated. Sound on the site clock needs none.
//! - **One way to cover what is missing** ([`conceal`]): a short gap is played over with
//!   the sound before it, a longer one fades to silence, and every one is counted.
//! - **One taking end** ([`take`], [`fit`]): gives a card's sound its numbers on the
//!   site's timeline, from a fit of the card's clock to the site's.
//! - **One way to tell a need** ([`needs`]): the side that receives says what its path
//!   needs and when its source is taken anew; the side that plays then begins anew too.
//! - **One way to count what has no numbers** ([`counted`]): another maker's sound gets
//!   them where it is received, and is on the one path from there on.
//! - **One playing end** ([`play`]): gives an output the samples whose time has come,
//!   and moves to another delay without a step.
//! - **A card may lead** ([`lead`]): without a site clock a card's own count is the
//!   timeline, and what it takes and plays needs no converter.
//! - **Three ends** ([`ends`]): a card that takes sound, a network that brings it and
//!   a card that plays it, each put together from the parts above. Whoever places a
//!   source's sound itself judges its clock by the same rules ([`ends::SoundJudge`]).
//! - **One last stage** ([`last`]): every output ends in the same gain, peak control and
//!   dither, with its delay stated and what it had to do counted.
//! - **One way to change what a sound thread runs** ([`mail`]): a change is made ready
//!   elsewhere and taken between two blocks; the sound thread never waits for it.
//! - **One way to see that nothing is heard** ([`unheard`]): sound that arrives and is all
//!   missing when it is due is told by whoever plays it.
//! - **One way to read the time** ([`moment`]): another clock read for a single moment is
//!   nothing to a card or a screen, and one that stays is followed at once.
//! - **One way to tell lateness of one's own** ([`still`]): what lay here while the program
//!   stood still was not late on its way, and is not learned as that.
//! - **One way to ride out a sender that is short of processor** ([`brief`]): sound that comes
//!   in bursts for a while is waited for at once and for that while only.
//! - **One way to hand things on** ([`pass`]): block by block from one thread to another,
//!   neither waiting for the other.
//!
//! Nothing here reads a clock. Time comes in as an argument, so an hour of jitter, drift
//! and clock loss runs in a test in seconds, with the figures that ship.

mod aside;
mod behind;
pub mod brief;
pub mod conceal;
pub mod convert;
pub mod counted;
pub mod dead;
pub mod delay;
pub mod ends;
pub mod fit;
pub mod group;
pub mod last;
pub mod lead;
pub mod mail;
mod missed;
pub mod moment;
pub mod needs;
pub mod pass;
pub mod pause;
pub mod play;
pub mod ring;
pub mod safety;
mod slide;
pub mod still;
pub mod take;
pub mod time;
pub mod together;
pub mod unheard;
mod way;
