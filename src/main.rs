use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use std::{
    path::PathBuf,
    process::Command,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;

const MAX_FILE_BYTES: usize = 15 * 1024 * 1024;
const CONVERT_TIMEOUT_SECS: u64 = 120;

#[derive(Clone)]
struct AppState {
    token: Arc<String>,
    semaphore: Arc<Semaphore>,
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get("x-worker-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == expected)
        .unwrap_or(false)
}

fn convert_in_background(docx: Vec<u8>) -> Result<Vec<u8>, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let base: PathBuf = std::env::temp_dir().join(format!("boletines-worker-{nanos}"));
    let profile = base.join("profile");
    std::fs::create_dir_all(&profile).map_err(|e| e.to_string())?;
    let input = base.join("input.docx");
    std::fs::write(&input, docx).map_err(|e| e.to_string())?;

    let output = Command::new("timeout")
        .arg(CONVERT_TIMEOUT_SECS.to_string())
        .arg("soffice")
        .arg(format!("-env:UserInstallation=file://{}", profile.display()))
        .args([
            "--headless",
            "--norestore",
            "--convert-to",
            "pdf",
            "--outdir",
        ])
        .arg(&base)
        .arg(&input)
        .output()
        .map_err(|e| format!("No se pudo ejecutar LibreOffice: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let _ = std::fs::remove_dir_all(&base);
        return Err(format!(
            "LibreOffice falló ({}): {} {}",
            output.status, stderr.trim(), stdout.trim()
        ));
    }

    let pdf_path = base.join("input.pdf");
    let pdf = std::fs::read(&pdf_path)
        .map_err(|e| format!("LibreOffice no generó el PDF: {e}"));
    let _ = std::fs::remove_dir_all(&base);
    pdf
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "service": "boletines-worker" }))
}

async fn convert(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !authorized(&headers, &state.token) {
        return error(StatusCode::UNAUTHORIZED, "Token inválido.");
    }

    let mut file_bytes: Option<Vec<u8>> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() == Some("file") {
                    let file_name = field.file_name().unwrap_or("input.docx").to_string();
                    if !file_name.to_lowercase().ends_with(".docx") {
                        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Solo se acepta DOCX.");
                    }
                    match field.bytes().await {
                        Ok(bytes) => {
                            if bytes.len() > MAX_FILE_BYTES {
                                return error(StatusCode::PAYLOAD_TOO_LARGE, "Archivo demasiado grande.");
                            }
                            file_bytes = Some(bytes.to_vec());
                        }
                        Err(_) => return error(StatusCode::BAD_REQUEST, "No se pudo leer el archivo."),
                    }
                }
            }
            Ok(None) => break,
            Err(_) => return error(StatusCode::BAD_REQUEST, "Multipart inválido."),
        }
    }

    let Some(docx) = file_bytes else {
        return error(StatusCode::BAD_REQUEST, "Falta el campo file.");
    };

    let permit = match state.semaphore.acquire().await {
        Ok(p) => p,
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "Worker ocupado."),
    };
    let result = tokio::task::spawn_blocking(move || convert_in_background(docx)).await;
    drop(permit);

    match result {
        Ok(Ok(pdf)) => {
            let mut response = Response::new(Bytes::from(pdf).into());
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/pdf"),
            );
            response
        }
        Ok(Err(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Worker error: {e}")),
    }
}

#[tokio::main]
async fn main() {
    let token = std::env::var("WORKER_TOKEN").expect("WORKER_TOKEN es obligatorio");
    let port = std::env::var("PORT").unwrap_or_else(|_| "10000".to_string());
    let state = AppState {
        token: Arc::new(token),
        semaphore: Arc::new(Semaphore::new(1)),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/convert", post(convert))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("No se pudo abrir el puerto");
    println!("boletines-worker escuchando en 0.0.0.0:{port}");
    axum::serve(listener, app).await.expect("Worker caído");
}
