// SPDX-License-Identifier: Apache-2.0

pub async fn confirm_pairing() -> bool {
    println!("Did the pairing code on your BitBox match the code above? Type \"yes\" to confirm:");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok() && answer.trim() == "yes"
}
