//! Local release helper using the same facade as rf::Artifact.
use rf_artifact::Artifact;
use std::{env, error::Error};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [op, dir] if op == "signer" => Artifact::generate_signer(dir)?,
        [op, dir] if op == "recipient" => Artifact::generate_recipient(dir)?,
        [op, input] if op == "encrypt" => println!("{}", Artifact::encrypt(input)?.display()),
        [op, input, output] if op == "decrypt" => Artifact::decrypt(input, output)?,
        _ => {
            return Err(
                "expected signer DIR, recipient DIR, encrypt INPUT or decrypt INPUT OUTPUT".into(),
            )
        }
    }
    Ok(())
}
