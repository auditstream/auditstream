//! Prints the SQL that plants the `search_path` look-alikes of [`auditstream_testkit::hijack`]
//! (run it as the database owner or a superuser), or, with the argument `hits`, the query that
//! lists the planted objects that ran.

fn main() {
    if std::env::args().nth(1).as_deref() == Some("hits") {
        println!("{};", auditstream_testkit::hijack::HITS_SQL);
    } else {
        print!("{}", auditstream_testkit::hijack::plant_sql());
    }
}
