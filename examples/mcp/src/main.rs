//! Notes that an AI client can save and search. With Claude Code:
//! `claude mcp add --transport http notes http://127.0.0.1:8080/mcp`

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use anyhow::Result;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::schemars;
use serde::Deserialize;
use tako::Backend;
use tako::Server;
use tako::extractors::state::State;
use tako::mcp::Extract;
use tako::mcp::Mcp;
use tako::router::Router;
use tako::server::Http1;

type Notes = Arc<Mutex<Vec<String>>>;

#[derive(Deserialize, schemars::JsonSchema)]
struct NewNote {
  /// The text to remember.
  text: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Search {
  /// Words that a note must contain, in any case.
  query: String,
}

#[derive(Clone)]
struct NoteTools;

#[rmcp::tool_router(server_handler)]
impl NoteTools {
  #[rmcp::tool(description = "Saves a note and returns its number")]
  async fn save_note(
    &self,
    Extract(State(notes)): Extract<State<Notes>>,
    Parameters(NewNote { text }): Parameters<NewNote>,
  ) -> String {
    let mut notes = notes.lock().unwrap_or_else(PoisonError::into_inner);
    notes.push(text);
    format!("Saved as note {}", notes.len())
  }

  #[rmcp::tool(description = "Lists the notes that contain the query")]
  async fn search_notes(
    &self,
    Extract(State(notes)): Extract<State<Notes>>,
    Parameters(Search { query }): Parameters<Search>,
  ) -> String {
    let query = query.to_lowercase();
    let notes = notes.lock().unwrap_or_else(PoisonError::into_inner);
    let found = notes
      .iter()
      .filter(|note| note.to_lowercase().contains(&query))
      .cloned()
      .collect::<Vec<_>>();
    if found.is_empty() {
      return "No note matches".into();
    }
    found.join("\n")
  }
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.with_state(Notes::default());
  router.post("/mcp", Mcp::new(NoteTools));

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;
  Ok(())
}
