//! Applications cannot get a handle from a node in safe mode.

use amigo_mesh::start::SafeNode;
use amigo_mesh::storage::driver::FlashDriver;

fn applications<R, A, D: FlashDriver, T, P>(node: SafeNode<R, A, D, T, P, 8, 16>) {
    let (_mesh, _console, _radio, _runner) = node.split();
}

fn main() {}
