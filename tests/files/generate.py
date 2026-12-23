# /// script
# requires-python = ">=3.12"
# dependencies = ["duckdb", "fastparquet", "odfpy", "openpyxl", "pandas", "polars", "pyarrow", "xlsxwriter", "xlwt"]
# ///
"""Writes the same table with different programs, for the tests in src/formats/mod.rs.

    uv run tests/files/generate.py
"""

import datetime as dt
import gzip
import zipfile
from pathlib import Path

import duckdb
import pandas as pd
import polars as pl
import pyarrow as pa
import pyarrow.feather as feather
import pyarrow.parquet as pq
import xlwt

HERE = Path(__file__).parent
ROWS = 120
START = dt.datetime(2025, 6, 14, 23, 59, 30)

time = [START + dt.timedelta(milliseconds=500 * i) for i in range(ROWS)]
speed = [None if i % 10 == 3 else round(20 + (i * 37 % 100) / 8, 3) for i in range(ROWS)]
gear = [1 + i // 30 for i in range(ROWS)]
light = [i % 40 < 20 for i in range(ROWS)]
note = [{0: "start", 50: "brücke, \"old\"", 119: "end"}.get(i) for i in range(ROWS)]
NAMES = ["time", "speed [km/h]", "gear", "light", "note"]
frame = pd.DataFrame(dict(zip(NAMES, [time, speed, gear, light, note])))
table = pa.table(
    [
        pa.array(time, pa.timestamp("us")),
        pa.array(speed, pa.float64()),
        pa.array(gear, pa.int32()),
        pa.array(light, pa.bool_()),
        pa.array(note, pa.string()),
    ],
    names=NAMES,
)


def parquet():
    def write(name, table=table, **options):
        pq.write_table(table, HERE / f"{name}.parquet", **options)

    write("snappy")
    write("zstd-v2", compression="zstd", data_page_version="2.0", row_group_size=50)
    write("gzip-plain", compression="gzip", use_dictionary=False)
    write("lz4-int96", compression="lz4", use_deprecated_int96_timestamps=True, data_page_size=200)
    delta = {"time": "DELTA_BINARY_PACKED", "gear": "DELTA_BINARY_PACKED", "note": "DELTA_BYTE_ARRAY"}
    delta |= {"speed [km/h]": "BYTE_STREAM_SPLIT", "light": "RLE"}
    write("delta", compression="none", use_dictionary=False, column_encoding=delta, data_page_version="2.0")
    lengths = {"note": "DELTA_LENGTH_BYTE_ARRAY"}
    write("lengths", compression="none", use_dictionary=False, column_encoding=lengths)
    pl.from_arrow(table).write_parquet(HERE / "polars.parquet")
    duckdb.sql(f"copy (select * from frame) to '{HERE / 'duckdb.parquet'}' (format parquet)")
    frame.to_parquet(HERE / "fastparquet.parquet", engine="fastparquet")
    frame.set_index("time").to_parquet(HERE / "pandas-index.parquet")


def arrow():
    feather.write_feather(table, HERE / "lz4.feather")
    feather.write_feather(table, HERE / "zstd.feather", compression="zstd", chunksize=50)
    words = table.set_column(4, NAMES[4], table[4].dictionary_encode())
    with pa.ipc.new_stream(HERE / "stream.arrow", words.schema) as w:
        w.write_table(words, max_chunksize=50)
    pl.from_arrow(table).write_ipc(HERE / "polars.arrow")


def sheets():
    with pd.ExcelWriter(HERE / "openpyxl.xlsx", engine="openpyxl") as w:
        frame.to_excel(w, sheet_name="Ride", index=False)
    with pd.ExcelWriter(HERE / "several.xlsx", engine="xlsxwriter") as w:
        about = w.book.add_worksheet("About")
        about.write_row(0, 0, ["Logger", "X100"])
        about.write_row(1, 0, ["Serial", 42])
        # Below a title, and not in the first column.
        frame.to_excel(w, sheet_name="Ride", index=False, startrow=4, startcol=1)
        w.sheets["Ride"].write(0, 1, "Test ride")
        w.sheets["Ride"].write_row(1, 1, ["Driver", "Vlad"])
        frame[["time", "gear"]].to_excel(w, sheet_name="Gears", index=False)
        w.book.add_worksheet("Empty")
    with pd.ExcelWriter(HERE / "calc.ods", engine="odf") as w:
        frame.to_excel(w, sheet_name="Ride", index=False)

    book = xlwt.Workbook()
    sheet = book.add_sheet("Ride")
    style = xlwt.easyxf(num_format_str="DD.MM.YYYY HH:MM:SS.0")
    for c, name in enumerate(NAMES):
        sheet.write(0, c, name)
        for r, v in enumerate(frame[name]):
            if c == 0:
                # Given a date, xlwt would drop the fractions of a second.
                sheet.write(r + 1, c, (v - dt.datetime(1899, 12, 30)) / dt.timedelta(days=1), style)
            elif not pd.isna(v):
                sheet.write(r + 1, c, v if isinstance(v, str) else float(v) if c == 1 else bool(v) if c == 3 else int(v))
    book.save(HERE / "old.xls")


def text():
    texts = frame.assign(time=frame["time"].dt.strftime("%Y-%m-%d %H:%M:%S.%f"))
    texts.to_json(HERE / "records.json", orient="records", force_ascii=False)
    texts.to_json(HERE / "lines.jsonl", orient="records", lines=True)
    texts.to_json(HERE / "split.json", orient="split", index=False)
    frame.to_json(HERE / "columns.json", date_unit="ms")
    csv = texts.to_csv(index=False).encode()
    (HERE / "ride.csv.gz").write_bytes(gzip.compress(csv, mtime=0))
    (HERE / "ride.csv.zst").write_bytes(pa.compress(csv, "zstd", asbytes=True))
    with zipfile.ZipFile(HERE / "rides.zip", "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in [("a/ride.csv", csv), ("b/ride.parquet", (HERE / "snappy.parquet").read_bytes())]:
            z.writestr(zipfile.ZipInfo(name, (2025, 6, 14, 0, 0, 0)), data, zipfile.ZIP_DEFLATED)
        z.writestr(zipfile.ZipInfo("read me.pdf", (2025, 6, 14, 0, 0, 0)), b"%PDF-1.7")


parquet()
arrow()
sheets()
text()
