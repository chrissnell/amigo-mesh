//! Text commands: how they are read, and what is answered.
//!
//! The comparisons need the libraries that `make stock` builds.

#[path = "command/lines.rs"]
mod lines;
#[path = "command/node.rs"]
mod node;
#[path = "command/numbers.rs"]
mod numbers;
#[path = "command/regions.rs"]
mod regions;
#[path = "command/settings.rs"]
mod settings;
#[path = "command/stock.rs"]
mod stock;
#[path = "command/stock_differences.rs"]
mod stock_differences;
