//! Prints Airway's SRP client values for given inputs (used to cross-check
//! against srptools/pyatv). Args: <a hex> <salt hex> <B hex> <pin>
use airway::airplay_video::hap::SrpClient;
fn unhex(s: &str) -> Vec<u8> { (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect() }
fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let c = SrpClient::new(&unhex(&a[0]));
    let p = c.prove("Pair-Setup", &a[3], &unhex(&a[1]), &unhex(&a[2])).unwrap();
    println!("{}\n{}\n{}", hex(&p.public), hex(&p.proof), hex(&p.key));
}
