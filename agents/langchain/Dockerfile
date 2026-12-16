FROM python:3.12-slim
WORKDIR /app
COPY src/ /app
RUN pip install --no-cache-dir \
    "langchain==1.7.0" \
    "langchain-core==1.9.5" \
    "langchain-openai==1.8.10" \
    "langgraph==1.3.3" \
    "httpx==0.28.1" \
    "a2a-sdk[http-server]==0.3.26" \
    "starlette==1.10.0" \
    "python-dotenv==1.2.2" \
    "uvicorn==0.52.0" \
    "click==8.4.2" \
    "opentelemetry-api==1.46.1" \
    "opentelemetry-sdk==1.46.1" \
    "opentelemetry-distro==0.67b1" \
    "opentelemetry-exporter-otlp==1.46.1" \
    "opentelemetry-exporter-otlp-proto-grpc==1.46.1" \
    "opentelemetry-instrumentation-httpx==0.67b1" \
    "opentelemetry-instrumentation-starlette==0.67b1" \
    "opentelemetry-instrumentation-openai-v2==2.4b0" \
    "opentelemetry-util-genai==1.1b0" \
    "opentelemetry-instrumentation-openai==0.64.1" \
    "opentelemetry-instrumentation-langchain==0.64.1"
ENV PYTHONUNBUFFERED=1
CMD ["python", "__main__.py", "--host", "0.0.0.0", "--port", "8000"]
