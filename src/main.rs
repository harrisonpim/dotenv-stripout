use std::io::{Read, Write};

fn main() {
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data).expect("read stdin");
    let result = dotenv_stripout::strip::strip(&data);
    std::io::stdout().write_all(&result.output).expect("write stdout");
}
