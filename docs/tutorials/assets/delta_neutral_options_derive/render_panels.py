"""
Render the ETH tutorial panels from the Derive runner log in DN_LOG.
"""

import sys
from pathlib import Path

OUT = Path(__file__).resolve().parent
sys.path.insert(0, str(OUT.parent))

from delta_neutral_panels import render_panels

if __name__ == "__main__":
    render_panels(OUT, "DERIVE", "ETH", "USDC")
