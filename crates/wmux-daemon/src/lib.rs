//! Background session daemon for wmux (ConPTY hosting, terminal state machine, IPC, notifications).

pub mod git;
pub mod notify;
pub mod pipe_server;
pub mod pty;
pub mod shells;
pub mod state;
pub mod terminal;
