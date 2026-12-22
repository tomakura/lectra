"""Local JSON-lines worker embedded in the desktop binary."""
import base64
import hashlib
import json
import os
import sys
import time
from array import array
from pathlib import Path


import moonshine_voice as moon

# Japanese streaming models, quantized_26_08_23.
HASHES = {
    "tiny": {
        "adapter.ort": "25f302e6203028e487d1b1f93db6fe5baf587373498062190160de70e0c4ae58",
        "cross_kv.ort": "170ee70aeb3c82fd067193add0d1a8619cd16d4de80a5e0239dac12d956e8575",
        "decoder_kv.ort": "ccc047610727f9fe039212a0b2370a7f970e80776376a229181a76998ff5af20",
        "encoder.ort": "6420c180be55732d10db7a85f8966237bbbeee3b47addab4790ed81c22dde2cf",
        "frontend.model.ort": "c6fdee4c81d421617b9571e43cf952dc1e7e4f45d0cb1dbf13104ee8af4ffd45",
        "frontend.weights.ort": "673a7177f030da9ce948daa1af44ec5425b6f0825348aacb80f6a01c18e42a07",
        "streaming_config.json": "d31afd7c2dd5ee9ae3fa232312c5b42cb3e4fe1c6e9c53d885f2bea63023790a",
        "tokenizer.bin": "9f2599f20c3a9b03d79dbe122e443647c6589ce8e5c73e65e5c5d6f73485d5de"
    },
    "small": {
        "adapter.ort": "edcf20b9d0bc0a92bc0ddf37d8b96599de35a6cbee970368ed74c774b055e546",
        "cross_kv.ort": "fbd18ec7b9514391d7121f4d4abec1be05a60e94a0f174061428380bf772c3e7",
        "decoder_kv.ort": "1246d81eeb96df05d0163dcd48ce271a061b01aa3aea047239fbde22485248be",
        "encoder.ort": "1da7cc82cb91d30ad9dc4e338fb80e7a2336b2c8ad634b826419222698fbe3a5",
        "frontend.model.ort": "de65092295f011a39ee569f03d073e3564d94252efd74ebde16d720bcc43e38b",
        "frontend.weights.ort": "4e89578a495a6c4dd5632e7acaf2fc38841e6831738c2702ef10f873125a14ec",
        "streaming_config.json": "12d16c7f5ea6734d197b79baf47914ea7e996d6fca8d303a19aca10d0617cecc",
        "tokenizer.bin": "9f2599f20c3a9b03d79dbe122e443647c6589ce8e5c73e65e5c5d6f73485d5de"
    }
}

def verify(folder, size):
    for name, digest in HASHES[size].items():
        if hashlib.sha256((folder / name).read_bytes()).hexdigest() != digest:
            raise ValueError(f"Moonshine checksum mismatch: {name}")


def trust_system_certificates():
    # requests only trusts its own list, so downloads fail behind a school / company TLS proxy
    # whose certificate is installed in the OS. Trust the OS store as well.
    import ssl
    from requests.adapters import HTTPAdapter

    original = HTTPAdapter.init_poolmanager

    def init_poolmanager(self, *args, **kwargs):
        kwargs.setdefault("ssl_context", ssl.create_default_context())
        return original(self, *args, **kwargs)

    HTTPAdapter.init_poolmanager = init_poolmanager


def install(folder, size, temp, progress):
    trust_system_certificates()
    # The caller owns `temp` (same volume as `folder`) and removes it, also after killing us.
    arch = getattr(moon.ModelArch, size.upper() + "_STREAMING")
    for attempt in range(5):
        try:
            path, _ = moon.get_model_for_language("ja", arch, cache_root=temp, on_progress=progress)
            break
        except OSError:  # includes every requests error; the next try resumes the partial file
            if attempt == 4:
                raise
            time.sleep(2)
    stage = Path(path)
    verify(stage, size)
    folder.mkdir(exist_ok=True)
    for name in HASHES[size]:
        (stage / name).replace(folder / name)
    (folder / "ready").touch()


def load(folder, size):
    # On Windows the native library reads paths as ANSI but receives UTF-8, so a non-ASCII
    # profile name fails with "Unknown error". Paths relative to the model folder are ASCII.
    previous = os.getcwd()
    os.chdir(folder)
    try:
        return moon.Transcriber(".", getattr(moon.ModelArch, size.upper() + "_STREAMING"))
    finally:
        os.chdir(previous)


def serve():
    # One continuous stream per recording: Moonshine segments speech into lines with its own VAD
    # and needs the run-up before an utterance, so it is only reopened when asked to (`reset`).
    transcriber = stream = None
    reported = set()
    for line in sys.stdin:
        req = json.loads(line)
        try:
            p = req["params"]
            folder, size = Path(p["folder"]), p["size"]
            result = ""
            if req["method"] == "install":
                last_percent = -1

                def progress(fraction, _name):
                    nonlocal last_percent
                    if int(fraction * 100) == last_percent:
                        return
                    last_percent = int(fraction * 100)
                    print(json.dumps({"id": req["id"], "event": "progress", "data": fraction}), flush=True)

                install(folder, size, Path(p["temp"]), progress)
            elif req["method"] == "verify":
                verify(folder, size)
            else:
                if transcriber is None:
                    verify(folder, size)
                    transcriber = load(folder, size)
                fresh = p["reset"] or stream is None
                if fresh:
                    if stream is not None:
                        stream.close()
                    stream = transcriber.create_stream(update_interval=999)
                    stream.start()
                    reported = set()
                samples = array("h", base64.b64decode(p["pcm"]))
                if samples:
                    stream.add_audio([v / 32768 for v in samples])
                finish = p["finish"]
                transcript = stream.stop() if finish else stream.update_transcription()
                lines = []
                for line in transcript.lines:
                    if line.line_id in reported:
                        continue
                    complete = finish or line.is_complete
                    if complete:
                        reported.add(line.line_id)
                    text = line.text.strip()
                    if text:
                        lines.append({
                            "id": line.line_id, "start": line.start_time,
                            "text": text, "complete": complete,
                        })
                if finish:
                    stream.close()
                    stream = None
                result = {"fresh": fresh, "lines": lines}
            reply = {"ok": True, "result": result}
        except Exception as exc:
            reply = {"ok": False, "error": {"message": str(exc)}}
        print(json.dumps({"id": req["id"], **reply}), flush=True)


if __name__ == "__main__":
    serve()
