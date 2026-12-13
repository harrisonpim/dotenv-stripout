"""`python -m dotenv_stripout`: the same as the `dotenv-stripout` command."""

import sys

from .cli import main

if __name__ == "__main__":
    sys.exit(main())
