pub fn case_size(i: usize) -> usize {
    match i {
        0 => 220 * 1024,
        1 => 988 * 1024,
        _ => {
            let spread = (i / 2 * 137) % 291;
            (if i.is_multiple_of(2) {
                511 - spread
            } else {
                511 + spread
            }) * 1024
                + if i == 57 { 15729 } else { 0 }
        }
    }
}
