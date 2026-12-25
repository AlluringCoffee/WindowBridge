#![no_main]
use libfuzzer_sys::fuzz_target;
use wb_proto::{Decoder, Frame};

fuzz_target!(|data: &[u8]| {
    let mut d = Decoder::<Frame>::new();
    d.push(data);
    while let Some(Ok(_)) = d.next() {}
});
