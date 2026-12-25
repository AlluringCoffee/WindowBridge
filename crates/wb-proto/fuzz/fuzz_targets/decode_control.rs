#![no_main]
use libfuzzer_sys::fuzz_target;
use wb_proto::{Control, Decoder};

fuzz_target!(|data: &[u8]| {
    let mut d = Decoder::<Control>::new();
    d.push(data);
    while let Some(Ok(_)) = d.next() {}
});
