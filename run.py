"""Inicia o painel. Variáveis: PANEL_HOST, PANEL_PORT, PANEL_TLS_CERT, PANEL_TLS_KEY."""
import logging
import os
from pathlib import Path

import uvicorn


def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s")
    host = os.environ.get("PANEL_HOST", "0.0.0.0")
    port = int(os.environ.get("PANEL_PORT", "9443"))
    cert = os.environ.get("PANEL_TLS_CERT", "/etc/painel/tls/cert.pem")
    key = os.environ.get("PANEL_TLS_KEY", "/etc/painel/tls/key.pem")
    tls = {}
    if Path(cert).is_file() and Path(key).is_file():
        tls = {"ssl_certfile": cert, "ssl_keyfile": key}
        logging.info("HTTPS ativo em https://%s:%s", host, port)
    else:
        logging.warning("Sem certificado TLS: o painel vai responder em HTTP puro. Use só em rede confiável.")
    uvicorn.run("app.main:app", host=host, port=port, log_level="info", **tls)


if __name__ == "__main__":
    main()
