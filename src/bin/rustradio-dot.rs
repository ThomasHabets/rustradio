//! Export the graph published by a RustRadio IQ server as Graphviz DOT.
#[cfg(not(target_arch = "wasm32"))]
use std::io::{self, Write};

#[cfg(not(target_arch = "wasm32"))]
fn write_label(mut out: impl Write, label: &str) -> io::Result<()> {
    write!(out, "\"")?;
    for c in label.chars() {
        match c {
            '"' => write!(out, "\\\"")?,
            '\\' => write!(out, "\\\\")?,
            '\n' => write!(out, "\\n")?,
            '\r' => write!(out, "\\r")?,
            c if c.is_control() => write!(out, "\\\\u{{{:x}}}", u32::from(c))?,
            c => write!(out, "{c}")?,
        }
    }
    write!(out, "\"")
}

#[cfg(not(target_arch = "wasm32"))]
fn write_dot(
    mut out: impl Write,
    graph: &rustradio::iq_stream::proto::GetGraphResponse,
) -> io::Result<()> {
    // What rankdir should we use? Default?
    writeln!(out, "digraph {{\n  node [shape=box];")?;
    for (id, block) in graph.blocks.iter().enumerate() {
        write!(out, "  b{id} [label=")?;
        write_label(&mut out, block)?;
        writeln!(out, "];")?;
    }
    for edge in &graph.connections {
        write!(out, "  b{} -> b{}", edge.source, edge.target)?;
        if let Some(info) = &edge.stream_info {
            write!(out, " [label=")?;
            if let Some(rate) = info.sample_rate_hz {
                write_label(&mut out, &format!("{}\n{rate} Hz", info.name))?;
            } else {
                write_label(&mut out, &info.name)?;
            }
            write!(out, "]")?;
        }
        writeln!(out, ";")?;
    }
    writeln!(out, "}}")
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let usage = "Usage: rustradio-dot <http://host:port> > graph.dot";
    let mut args = std::env::args().skip(1);
    let uri = args.next();
    if matches!(uri.as_deref(), Some("-h" | "--help")) {
        println!("{usage}");
        return std::process::ExitCode::SUCCESS;
    }
    let Some(uri) = uri.filter(|_| args.next().is_none()) else {
        eprintln!("{usage}");
        return std::process::ExitCode::from(2);
    };

    match rustradio::iq_stream::get_graph(&uri).await {
        Ok(graph) => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            if let Err(error) = write_dot(&mut out, &graph).and_then(|()| out.flush()) {
                eprintln!("rustradio-dot: {error}");
                return std::process::ExitCode::FAILURE;
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("rustradio-dot: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use rustradio::iq_stream::proto::{GetGraphResponse, GraphConnection, StreamInfo};

    #[test]
    fn escapes_labels_and_preserves_parallel_edges() -> io::Result<()> {
        let graph = GetGraphResponse {
            blocks: vec!["quote \" and newline\n".into(), "sink".into()],
            connections: vec![
                GraphConnection {
                    source: 0,
                    target: 1,
                    stream_info: Some(StreamInfo {
                        name: r"literal \N".into(),
                        sample_rate_hz: Some(48000.0),
                        ..Default::default()
                    }),
                },
                GraphConnection {
                    source: 0,
                    target: 1,
                    stream_info: Some(StreamInfo {
                        name: "second".into(),
                        ..Default::default()
                    }),
                },
                GraphConnection {
                    source: 1,
                    target: 0,
                    stream_info: None,
                },
            ],
        };
        let mut dot = Vec::new();
        write_dot(&mut dot, &graph)?;
        assert_eq!(
            dot,
            br#"digraph {
  node [shape=box];
  b0 [label="quote \" and newline\n"];
  b1 [label="sink"];
  b0 -> b1 [label="literal \\N\n48000 Hz"];
  b0 -> b1 [label="second"];
  b1 -> b0;
}
"#
        );
        Ok(())
    }
}
