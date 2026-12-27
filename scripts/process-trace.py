#!/usr/bin/env python3

import argparse
import csv
import os
import sys
import util

def write_row(fields, writer, field_names):
    for field in fields:
        f = {key: field[key] for key in field_names if key in field}
        # Convert to integer
        util.convert_int(f, 'offset')
        util.convert_int(f, 'data_offset')
        util.convert_int(f, 'value')
        # Write them
        writer.writerow(f)

def write_entry(fields, writer, entry_names):
    # These are the same in all the rows of the entry
    e = {key: fields[0][key] for key in entry_names if key in fields[0]}
    util.convert_timestamp(e, 'datetime')
    util.convert_int(e, 'route')
    writer.writerow(e)

def process_trace(args):
    base = os.path.basename(args.trace)
    base = os.path.splitext(base)[0]
    entries = base + '.processed.entries.csv'
    fields = base + '.processed.fields.csv'

    with open(args.trace) as input_file, \
         open(entries, 'w') as entries_file, \
         open(fields, 'w') as fields_file:
        reader = csv.DictReader(input_file)
        entry_names = [
            'entry',
            'timestamp',
            'datetime',
            'function',
            'dropped',
            'pdf',
            'cs',
            'domain',
            'route',
            'adapter',
            'adapter_type',
        ]
        entries_writer = csv.DictWriter(entries_file, fieldnames=entry_names)
        entries_writer.writeheader()
        field_names = [
            'entry',
            'offset',
            'data_offset',
            'value',
            'name',
        ]
        fields_writer = csv.DictWriter(fields_file, fieldnames=field_names)
        fields_writer.writeheader()
        fields = []
        for row in reader:
            if fields and fields[0]['entry'] != row['entry']:
                write_entry(fields, entries_writer, entry_names)
                write_row(fields, fields_writer, field_names)
                fields = []
            fields.append(row)

        # Last one
        if fields:
            write_entry(fields, entries_writer, entry_names)
            write_row(fields, fields_writer, field_names)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(prog='process-trace',
                                     description='Split the trace CSV output into separate files.',
                                     epilog="""
Splits trace output into separate files, more suitable for inserting
into database. From file TRACE generates two files
TRACE.processed.entries.csv and TRACE.processed.fields.csv. These have
matching first field that is the trace line number.
                                     """)
    parser.add_argument('trace');
    args = parser.parse_args()

    process_trace(args)
