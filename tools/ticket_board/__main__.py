from __future__ import annotations

import argparse
from pathlib import Path

from .server import TicketBoardError, create_server, load_feature, resolve_feature_dir


def parser() -> argparse.ArgumentParser:
    value = argparse.ArgumentParser(
        description="Serve or validate a local structured-ticket board."
    )
    subcommands = value.add_subparsers(dest="command", required=True)
    for name in ("serve", "validate"):
        command = subcommands.add_parser(name)
        command.add_argument("feature", help="feature directory below .scratch")
        if name == "serve":
            command.add_argument("--port", type=int, default=8765)
    return value


def main() -> int:
    arguments = parser().parse_args()
    repo_root = Path.cwd().resolve()
    try:
        feature_dir = resolve_feature_dir(repo_root, arguments.feature)
        feature = load_feature(feature_dir)
    except TicketBoardError as error:
        print(f"ticket board invalid: {error}")
        return 2

    if arguments.command == "validate":
        print(
            f"valid: {len(feature['tickets'])} tickets; frontier {feature['frontier']}"
        )
        return 0

    server = create_server(repo_root, feature_dir, port=arguments.port)
    print(f"Ticket board: http://127.0.0.1:{server.server_address[1]}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
