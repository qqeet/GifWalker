use crate::profile::{Role, Settings};
use std::path::PathBuf;

#[derive(Debug)]
pub enum Action {
    Draft(Settings),
    Apply(Settings, bool),
    Cancel,
    Select(Role, PathBuf, bool),
    Reset(Role),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub id: String,
    pub label: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
