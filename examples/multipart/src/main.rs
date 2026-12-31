use std::collections::HashMap;

use http::Method;
use http::StatusCode;
use tako::Backend;
use tako::Server;
use tako::extractors::multipart::InMemoryFile;
use tako::extractors::multipart::MultipartError;
use tako::extractors::multipart::TakoMultipart;
use tako::extractors::multipart::TakoTypedMultipart;
use tako::extractors::multipart::UploadedFile;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;

#[derive(serde::Deserialize)]
struct FileForm {
  description: String,
  file: UploadedFile,
}

async fn upload_file(
  TakoTypedMultipart { data, .. }: TakoTypedMultipart<FileForm, UploadedFile>,
) -> impl Responder {
  println!(
    "uploaded {:?} ({} bytes) — description: {}",
    data.file.file_name, data.file.size, data.description,
  );
  "File uploaded successfully"
}

#[derive(serde::Deserialize)]
struct ImageForm {
  title: String,
  image: InMemoryFile,
}

async fn upload_mem(
  TakoTypedMultipart { data, .. }: TakoTypedMultipart<ImageForm, InMemoryFile>,
) -> impl Responder {
  println!(
    "image '{}' received ({} bytes in memory)",
    data.title,
    data.image.data.len(),
  );
  "Image uploaded successfully"
}

async fn raw_with_file(
  TakoMultipart(mut form): TakoMultipart,
) -> Result<impl Responder, MultipartError> {
  let mut total_files = 0usize;
  while let Some(mut field) = form.next_field().await? {
    if let Some(fname) = field.file_name().map(str::to_owned) {
      total_files += 1;
      let mut size = 0usize;
      while let Some(chunk) = field.chunk().await? {
        size += chunk.len();
      }
      println!("received {fname} ({size} bytes)");
    }
  }

  Ok(format!("processed {total_files} file(s)"))
}

async fn raw_text(
  TakoMultipart(mut form): TakoMultipart,
) -> Result<impl Responder, MultipartError> {
  let mut fields = HashMap::new();
  while let Some(field) = form.next_field().await? {
    if field.file_name().is_some() {
      return Ok((StatusCode::BAD_REQUEST, "file not accepted".to_owned()));
    }
    let name = field.name().unwrap_or("noname").to_owned();
    fields.insert(name, field.text().await?);
  }
  Ok((
    StatusCode::OK,
    format!("processed {} text field(s)", fields.len()),
  ))
}

#[derive(serde::Deserialize)]
struct LoginForm {
  username: String,
  password: String,
}

async fn typed_text(
  TakoTypedMultipart { data, .. }: TakoTypedMultipart<LoginForm, UploadedFile>,
) -> impl Responder {
  println!(
    "login attempt: username='{}' (password length: {})",
    data.username,
    data.password.len(),
  );
  "typed text processed"
}

fn main() -> anyhow::Result<()> {
  let mut router = Router::new();
  router.route(Method::POST, "/upload_file", upload_file);
  router.route(Method::POST, "/upload_mem", upload_mem);
  router.route(Method::POST, "/raw_with_file", raw_with_file);
  router.route(Method::POST, "/raw_text", raw_text);
  router.route(Method::POST, "/typed_text", typed_text);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
