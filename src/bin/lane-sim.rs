// lane-sim: the UDP video lane simulator of the latency harness (harness/DESIGN.md 2.3-2.5).
//
// A thin shim like rustdesk-agent: everything lives in `librustdesk::udp_video::sim`, which can
// reach the crate-private lane, feedback, playout and QoS code. Built only with the `lane-sim`
// feature (Cargo.toml `required-features`):
//
//   cargo build --locked --profile sim --features "flutter lane-sim" --bin lane-sim
//
//   lane-sim run <scenario.json>    S1: the real lanes in one process over a loopback netem proxy
//   lane-sim s0 <scenario.json>     S0: virtual time, estimator and playout over the same netem
//   lane-sim selftest               short built-in checks of both tiers

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(librustdesk::lane_sim_main(args));
}
