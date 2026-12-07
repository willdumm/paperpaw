//! Sleepdash: a picture of the weather and the tides, made by the user's own
//! server, as the sleep screen. The device fetches it as it goes to sleep and
//! asks to be woken on a schedule to fetch it again (`schedule`).

#![no_std]

#[cfg(test)]
extern crate std;

pub mod schedule;
