# File stream

Serves `test.txt` from the working directory with `FileStream`, which reads the
file in chunks while it sends it.

```bash
cd examples/file-stream
echo "Hello from a file" > test.txt
cargo run
```

```bash
curl -i http://127.0.0.1:8080/file
```

`FileStream::from_path` also sets the size, the `ETag` and `Last-Modified`, and
`FileStream::try_range_response` answers a `Range` request. See
[Streams](https://tako.rust-dd.com/docs/v3/streams).
