//! Everything that goes through all the rows of a file: reading, joining, computing and thinning out for drawing.

pub mod csv;
pub mod draw;
pub mod expr;
pub mod formats;
pub mod join;
pub mod live;
pub mod numbers;
pub mod par;
pub mod series;
pub mod source;
pub mod time;
pub mod timeline;
