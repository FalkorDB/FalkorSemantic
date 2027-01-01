# Installation Guide

This guide covers all methods for installing and deploying FalkorSemantic.

## Table of Contents

- [System Requirements](#system-requirements)
- [Quick Install (Docker)](#quick-install-docker)
- [Build from Source](#build-from-source)
- [Redis Configuration](#redis-configuration)
- [Kubernetes Deployment](#kubernetes-deployment)
- [Verifying Installation](#verifying-installation)

## System Requirements

### Minimum Requirements

| Component | Requirement |
|-----------|-------------|
| CPU | 2 cores |
| RAM | 4 GB |
| Disk | 10 GB SSD |
| OS | Linux (Ubuntu 20.04+, Debian 11+, RHEL 8+) |

### Recommended for Production

| Component | Requirement |
|-----------|-------------|
| CPU | 8+ cores |
| RAM | 32 GB+ |
| Disk | NVMe SSD |
| OS | Linux with kernel 5.4+ |

### Software Dependencies

- **Rust**: 1.96 or later (for building from source)
- **Redis**: 7.0 or later, or **Valkey** 9.x
- **FalkorDB**: 4.0 or later (bundled or separate); the Docker image is based on FalkorDB 6.4.2 (Valkey 9.2)
- **Docker**: 20.10+ (for containerized deployment)

## Quick Install (Docker)

The image has FalkorDB with the FalkorSemantic module. The volume keeps the data:

```bash
docker run -d --name falkorsemantic -p 127.0.0.1:6379:6379 \
  -v falkorsemantic-data:/var/lib/falkordb/data falkordb/falkorsemantic:latest

# Verify
docker exec falkorsemantic redis-cli PING
# Expected: PONG
```

The tag `latest` is the newest release, `x.y.z` is a fixed one, and `edge` is the current `main` branch.

`VALKEY_ARGS` sets options of the server, such as `-e VALKEY_ARGS="--appendonly yes"`. Set a password with
`--requirepass` before you let other machines connect.

`FALKORDB_ARGS` sets options of FalkorDB, and replaces the defaults `MAX_QUEUED_QUERIES 25 TIMEOUT 1000 RESULTSET_SIZE -1`.
Keep `RESULTSET_SIZE -1`, which means no limit for the rows of a result. With a limit, queries and updates with more rows
fail. Images before 0.3.0 had a limit of 10,000, and returned incomplete results without an error.

### Custom Docker Image

To build the image from the sources:

```bash
git clone https://github.com/FalkorDB/FalkorSemantic.git
cd FalkorSemantic
make docker-build
```

This makes `falkordb/falkorsemantic:latest` on your computer, which the `docker run` command above then uses.
If you ran that command before, first stop its server, which saves the data to the
volume, and remove the container:

```bash
# Wait until all data is saved, however long it takes
docker stop -t -1 falkorsemantic && docker rm falkorsemantic
```

`make docker-run` starts the image for a short test, without a password and only for this computer. All data is
lost when that container stops.

## Build from Source

### Prerequisites

Install Rust and development tools:

```bash
# Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env

# Verify installation
rustc --version  # Should be 1.96+

# Install build dependencies (Ubuntu/Debian)
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev

# Install build dependencies (RHEL/CentOS)
sudo dnf install -y gcc make openssl-devel
```

### Building the Module

```bash
# Clone repository
git clone https://github.com/FalkorDB/FalkorSemantic.git
cd FalkorSemantic

# Build release version
cargo build --release --package falkorsemantic-module

# The module is located at:
ls -la target/release/libfalkorsemantic_module.so
```

### Build Options

```bash
# Debug build (faster compilation, larger binary)
cargo build --package falkorsemantic-module

# Release build with optimizations
cargo build --release --package falkorsemantic-module

# Build with specific features
cargo build --release --package falkorsemantic-module

# Cross-compile for different architecture
cargo build --release --target x86_64-unknown-linux-musl
```

## Redis Configuration

### Loading the Module

FalkorSemantic needs the FalkorDB module, which must be loaded first.

#### Method 1: Command Line

```bash
redis-server --loadmodule /path/to/falkordb.so --loadmodule /path/to/libfalkorsemantic_module.so
```

#### Method 2: Redis Configuration File

Add to `redis.conf`:

```conf
# FalkorDB, then FalkorSemantic
loadmodule /path/to/falkordb.so
loadmodule /path/to/libfalkorsemantic_module.so

# Optional: Module-specific settings (not yet configurable at runtime)
```

Start Redis:

```bash
redis-server /path/to/redis.conf
```

#### Method 3: Runtime Loading

```bash
# FalkorDB must be loaded already
redis-cli MODULE LOAD /path/to/libfalkorsemantic_module.so
```

### Recommended Redis Settings

For optimal performance, add these to `redis.conf`:

```conf
# Memory management
maxmemory 16gb
maxmemory-policy noeviction

# Persistence (for production)
appendonly yes
appendfsync everysec

# Network
tcp-keepalive 300
timeout 0

# Limits
maxclients 10000

# Threading (Redis 7+)
io-threads 4
io-threads-do-reads yes
```

### Memory Considerations

FalkorSemantic stores RDF data in FalkorDB graphs. Memory usage depends on:

| Factor | Impact |
|--------|--------|
| Number of triples | ~200-500 bytes per triple |
| URI length | Longer URIs use more memory |
| Literal size | Large literals increase memory |
| Namespace compression | Reduces memory by 30-50% |

**Estimation formula:**
```
Memory (GB) ≈ (triples × 0.0003) + (unique_iris × 0.0001)
```

## Kubernetes Deployment

### Helm Chart (Coming Soon)

```bash
helm repo add falkorsemantic https://charts.falkorsemantic.io
helm install my-release falkorsemantic/falkorsemantic
```

### Manual Deployment

Create a Secret with the password of the server, without spaces in it:

```bash
openssl rand -hex 32 | tr -d '\n' |
  kubectl create secret generic falkorsemantic-password --from-file=password=/dev/stdin
```

Create a PersistentVolumeClaim for the data:

```yaml
# pvc.yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: falkorsemantic-data
spec:
  accessModes:
  - ReadWriteOnce
  resources:
    requests:
      storage: 20Gi
```

Create the Deployment:

```yaml
# deployment.yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: falkorsemantic
spec:
  replicas: 1
  # Two servers must not use the same data.
  strategy:
    type: Recreate
  selector:
    matchLabels:
      app: falkorsemantic
  template:
    metadata:
      labels:
        app: falkorsemantic
    spec:
      # Time to save the data at the end
      terminationGracePeriodSeconds: 600
      containers:
      - name: falkorsemantic
        image: falkordb/falkorsemantic:latest
        ports:
        - containerPort: 6379
        env:
        - name: PASSWORD
          valueFrom:
            secretKeyRef:
              name: falkorsemantic-password
              key: password
        - name: VALKEY_ARGS
          value: "--requirepass $(PASSWORD) --maxmemory 8gb --maxmemory-policy noeviction"
        resources:
          requests:
            memory: "4Gi"
            cpu: "2"
          limits:
            memory: "16Gi"
            cpu: "8"
        volumeMounts:
        - name: data
          mountPath: /var/lib/falkordb/data
      volumes:
      - name: data
        persistentVolumeClaim:
          claimName: falkorsemantic-data
```

Create a Service:

```yaml
# service.yaml
apiVersion: v1
kind: Service
metadata:
  name: falkorsemantic
spec:
  selector:
    app: falkorsemantic
  ports:
  - port: 6379
    targetPort: 6379
  type: ClusterIP
```

Apply the manifests:

```bash
kubectl apply -f pvc.yaml
kubectl apply -f deployment.yaml
kubectl apply -f service.yaml
```

To use the commands of the next section, forward the port in one terminal:

```bash
kubectl port-forward service/falkorsemantic 6379:6379
```

In another one, set the password, which `redis-cli` reads from this variable:

```bash
export REDISCLI_AUTH="$(kubectl get secret falkorsemantic-password -o jsonpath='{.data.password}' | base64 --decode)"
```

## Verifying Installation

### Check Module Loading

```bash
redis-cli MODULE LIST
```

Expected output:
```
1) 1) "name"
   2) "falkorsemantic"
   3) "ver"
   4) (integer) 1
```

### Test Basic Commands

```bash
# Create a graph
redis-cli RDF.GRAPH CREATE testgraph

# Insert a triple
redis-cli RDF.INSERT testgraph '<http://example.org/s> <http://example.org/p> "test" .'

# List graphs
redis-cli RDF.GRAPH LIST

# Clean up
redis-cli RDF.GRAPH DROP testgraph
```

### Health Check Script

Save as `healthcheck.sh`:

```bash
#!/bin/bash

HOST=${1:-localhost}
PORT=${2:-6379}

# Check Redis connection
if ! redis-cli -h $HOST -p $PORT PING > /dev/null 2>&1; then
    echo "ERROR: Cannot connect to Redis"
    exit 1
fi

# Check module loaded
if ! redis-cli -h $HOST -p $PORT MODULE LIST | grep -q "falkorsemantic"; then
    echo "ERROR: FalkorSemantic module not loaded"
    exit 1
fi

# Test basic operation
TEST_GRAPH="__healthcheck_$(date +%s)"
redis-cli -h $HOST -p $PORT RDF.GRAPH CREATE $TEST_GRAPH > /dev/null 2>&1
redis-cli -h $HOST -p $PORT RDF.GRAPH DROP $TEST_GRAPH > /dev/null 2>&1

echo "OK: FalkorSemantic is healthy"
exit 0
```

Run:
```bash
chmod +x healthcheck.sh
./healthcheck.sh localhost 6379
```

## Next Steps

- [Command Reference](reference/COMMANDS.md) - Learn all available commands
- [Quick Start Examples](examples/QUICKSTART.md) - Try example queries
- [Performance Tuning](guides/PERFORMANCE.md) - Optimize for your workload
