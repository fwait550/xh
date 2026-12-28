"""Read the subset of ANSI emitted by xh into a visible grid for PTY tests."""
import codecs
import re
import unicodedata

CSI = re.compile(r'\x1b\[([0-?]*[ -/]*)([@-~])')


class Screen:
    def __init__(self, rows, cols):
        self.utf8 = codecs.getincrementaldecoder('utf-8')()
        self.pending = ''
        self.row = self.col = 0
        self.resize(rows, cols)

    def resize(self, rows, cols):
        # The renderer invalidates the entire frame on resize.
        self.grid = [[' '] * cols for _ in range(rows)]
        self.rows, self.cols = rows, cols
        self.row, self.col = min(self.row, rows - 1), min(self.col, cols - 1)

    def text(self):
        return '\n'.join(''.join(line).rstrip() for line in self.grid)

    def feed(self, chunk):
        data = self.pending + self.utf8.decode(chunk)
        start = 0
        while start < len(data):
            if data[start] == '\x1b':
                # OSC and APC (Kitty Graphics) may straddle reads. Only OSC
                # also accepts BEL instead of the ST terminator.
                if data.startswith(('\x1b]', '\x1b_'), start):
                    bel = data.find('\x07', start + 2) if data[start + 1] == ']' else -1
                    st = data.find('\x1b\\', start + 2)
                    ends = [end for end in (bel + 1 if bel != -1 else -1,
                                            st + 2 if st != -1 else -1) if end != -1]
                    if not ends:
                        break
                    start = min(ends)
                    continue
                match = CSI.match(data, start)
                if not match:
                    break
                params, final = match.groups()
                if params == '?1049' and final in 'hl':
                    self.resize(self.rows, self.cols)
                    self.row = self.col = 0
                elif final == 'H':
                    row, _, col = params.partition(';')
                    self.row = min(int(row or 1), self.rows) - 1
                    self.col = min(int(col or 1), self.cols) - 1
                elif final == 'K':
                    self.grid[self.row][self.col:] = [' '] * (self.cols - self.col)
                start = match.end()
                continue
            char = data[start]
            start += 1
            if char == '\r':
                self.col = 0
            elif char == '\n':
                self.row = min(self.rows - 1, self.row + 1)
            elif self.col < self.cols:
                width = 2 if unicodedata.east_asian_width(char) in 'WF' else 1
                if self.col + width <= self.cols:
                    self.grid[self.row][self.col] = char
                    if width == 2:
                        self.grid[self.row][self.col + 1] = ''
                self.col += width
        self.pending = data[start:]
