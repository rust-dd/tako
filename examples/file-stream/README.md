# File stream

Serves `test.txt` from the working directory with `FileStream::from_path`, which
sends the file in chunks and sets its size, `ETag` and `Last-Modified`.

```bash
cd examples/file-stream
cargo run
```

```bash
curl -i http://127.0.0.1:8080/file
```

`FileStream::try_range_response` answers a `Range` request. See
[Streams](https://tako.rust-dd.com/docs/v3/streams).
