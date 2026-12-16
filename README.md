# Boletines Worker

Worker mínimo en Rust + LibreOffice para convertir DOCX de boletines a PDF.

- `GET /health`
- `POST /convert` multipart `file` (DOCX), header `x-worker-token`.
- `POST /inspect` multipart `file` (PDF), header `x-worker-token`.
- Un DOCX por request; el split por estudiante lo hace la app.
- Convierte con LibreOffice headless, en serie (semáforo 1), y borra temporales.
- Extrae texto de PDFs con `pdftotext -layout -enc UTF-8` (paquete
  `poppler-utils`), límite 15 MB, timeout 60 s y respuesta
  `{"text": "..."}` (texto vacío si el PDF no tiene texto).
- La extracción usa un semáforo propio (2 concurrentes) para no bloquear
  las conversiones de LibreOffice.
- Fuentes métricas compatibles: Liberation (Arial/Times), Carlito (Calibri),
  Caladea (Cambria).
