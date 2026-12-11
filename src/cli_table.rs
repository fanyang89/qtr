use comfy_table::{LineStyle, Table, presets::NOTHING};

pub fn print_table(headers: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    let mut table = Table::new();
    table
        .load_style(NOTHING.header_separator(LineStyle::none().fill('═').junction('═')))
        .set_header(headers.to_vec());

    for row in rows {
        table.add_row(row);
    }

    println!("{table}");
}
