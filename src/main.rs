//! dtaostats-native: dtaostats.json produced by the subtensor runtime itself.

fn main() {
    let v = node_subtensor_runtime::VERSION;
    println!("{} runtime, spec_version {}", v.spec_name, v.spec_version);
}
