"""Minimal CSV parsing."""


def parse_csv(text):
    """Parse CSV text into a list of rows (lists of strings).

    Rows end at a newline (or CRLF). Fields are comma separated. A field wrapped in
    double quotes may contain commas and newlines, and a doubled quote ("") inside
    it stands for one literal quote. A trailing newline does not create an extra row.
    """
    raise NotImplementedError
