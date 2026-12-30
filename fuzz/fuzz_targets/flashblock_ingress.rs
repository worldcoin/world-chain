#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    world_chain_fuzz::check_flashblock_ingress(input);
});
