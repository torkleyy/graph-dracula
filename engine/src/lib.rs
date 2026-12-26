//! Everything that goes through all the rows of a file: reading, joining, computing and thinning out for drawing.

pub mod csv;
pub mod cut;
pub mod draw;
pub mod expr;
pub mod formats;
pub mod join;
pub mod live;
pub mod load;
mod marks;
mod math;
pub mod numbers;
pub mod par;
pub mod parcel;
pub mod series;
pub mod source;
mod spare;
pub mod time;
pub mod timeline;
