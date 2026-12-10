"""Tests for the worldzk CLI.

These tests check that the argparse-based CLI parses all subcommands and
their options, and that main() calls the right verifier method with the
parsed arguments. The verifier is mocked, so no RPC call is made.
"""

import argparse

# mock.call, not a module-level `call`: with it in this module's namespace,
# pytest's collection here took about 17 GB of memory.
from unittest import mock
from unittest.mock import MagicMock, patch

import pytest

from worldzk import cli
from worldzk.cli import _build_parser, main
from worldzk.tee_verifier import MLResult, TEEVerifier

RPC_URL = "http://localhost:8545"
CONTRACT = "0x" + "11" * 20
PRIVATE_KEY = "0x" + "aa" * 32
RESULT_ID = "0x" + "ab" * 32
READ_GLOBALS = ["--rpc-url", RPC_URL, "--contract", CONTRACT]
WRITE_GLOBALS = ["--rpc-url", RPC_URL, "--private-key", PRIVATE_KEY, "--contract", CONTRACT]


def _ml_result() -> MLResult:
    return MLResult(
        enclave="0x" + "ee" * 20,
        submitter="0x" + "55" * 20,
        model_hash=b"\x01" * 32,
        input_hash=b"\x02" * 32,
        result_hash=b"\x03" * 32,
        result=b"\xbe\xef",
        submitted_at=100,
        challenge_deadline=200,
        dispute_deadline=300,
        challenge_bond=7,
        prover_stake_amount=8,
        finalized=False,
        challenged=True,
        challenger="0x" + "66" * 20,
    )


def _main_without_exit(argv: list[str]) -> None:
    """Run main() and fail the test if it calls sys.exit."""
    try:
        main(argv)
    except SystemExit as exc:
        pytest.fail(f"main({argv}) exited with code {exc.code}")


class TestBuildParser:
    """Verify that the parser is constructed without errors."""

    def test_parser_is_created(self):
        parser = _build_parser()
        assert parser is not None
        assert parser.prog == "worldzk"


class TestHelpDoesNotError:
    """Calling --help should exit with code 0 (SystemExit)."""

    def test_top_level_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["--help"])
        assert exc_info.value.code == 0

    def test_submit_result_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["submit-result", "--help"])
        assert exc_info.value.code == 0

    def test_challenge_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["challenge", "--help"])
        assert exc_info.value.code == 0

    def test_finalize_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["finalize", "--help"])
        assert exc_info.value.code == 0

    def test_status_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["status", "--help"])
        assert exc_info.value.code == 0

    def test_is_valid_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["is-valid", "--help"])
        assert exc_info.value.code == 0

    def test_watch_help(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["watch", "--help"])
        assert exc_info.value.code == 0


class TestGlobalOptions:
    """Global options (--rpc-url, --private-key, --contract) parse correctly."""

    def test_all_global_options(self):
        parser = _build_parser()
        args = parser.parse_args([
            "--rpc-url", "http://localhost:8545",
            "--private-key", "0xdeadbeef",
            "--contract", "0x1234567890abcdef1234567890abcdef12345678",
            "status", "--result-id", "0x" + "ab" * 32,
        ])
        assert args.rpc_url == "http://localhost:8545"
        assert args.private_key == "0xdeadbeef"
        assert args.contract == "0x1234567890abcdef1234567890abcdef12345678"

    def test_global_options_default_to_none(self):
        parser = _build_parser()
        args = parser.parse_args(["status", "--result-id", "0x" + "00" * 32])
        assert args.rpc_url is None
        assert args.private_key is None
        assert args.contract is None


class TestSubmitResult:
    """Test parsing of the submit-result subcommand."""

    def test_all_required_args(self):
        parser = _build_parser()
        model_hash = "0x" + "aa" * 32
        input_hash = "0x" + "bb" * 32
        args = parser.parse_args([
            "submit-result",
            "--model-hash", model_hash,
            "--input-hash", input_hash,
            "--result", "0xdeadbeef",
            "--attestation", "0xcafe",
        ])
        assert args.command == "submit-result"
        assert args.model_hash == model_hash
        assert args.input_hash == input_hash
        assert args.result == "0xdeadbeef"
        assert args.attestation == "0xcafe"
        assert args.stake == 0  # default

    def test_with_stake(self):
        parser = _build_parser()
        args = parser.parse_args([
            "submit-result",
            "--model-hash", "0x" + "aa" * 32,
            "--input-hash", "0x" + "bb" * 32,
            "--result", "0xbeef",
            "--attestation", "0x00",
            "--stake", "100000000000000000",
        ])
        assert args.stake == 100000000000000000

    def test_missing_model_hash(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args([
                "submit-result",
                "--input-hash", "0x" + "bb" * 32,
                "--result", "0xbeef",
                "--attestation", "0x00",
            ])
        assert exc_info.value.code != 0

    def test_missing_input_hash(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args([
                "submit-result",
                "--model-hash", "0x" + "aa" * 32,
                "--result", "0xbeef",
                "--attestation", "0x00",
            ])
        assert exc_info.value.code != 0

    def test_missing_result(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args([
                "submit-result",
                "--model-hash", "0x" + "aa" * 32,
                "--input-hash", "0x" + "bb" * 32,
                "--attestation", "0x00",
            ])
        assert exc_info.value.code != 0

    def test_missing_attestation(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args([
                "submit-result",
                "--model-hash", "0x" + "aa" * 32,
                "--input-hash", "0x" + "bb" * 32,
                "--result", "0xbeef",
            ])
        assert exc_info.value.code != 0


class TestChallenge:
    """Test parsing of the challenge subcommand."""

    def test_required_args(self):
        parser = _build_parser()
        result_id = "0x" + "cc" * 32
        args = parser.parse_args(["challenge", "--result-id", result_id])
        assert args.command == "challenge"
        assert args.result_id == result_id
        assert args.bond == 0  # default

    def test_with_bond(self):
        parser = _build_parser()
        args = parser.parse_args([
            "challenge",
            "--result-id", "0x" + "cc" * 32,
            "--bond", "50000000000000000",
        ])
        assert args.bond == 50000000000000000

    def test_missing_result_id(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["challenge"])
        assert exc_info.value.code != 0


class TestFinalize:
    """Test parsing of the finalize subcommand."""

    def test_required_args(self):
        parser = _build_parser()
        result_id = "0x" + "dd" * 32
        args = parser.parse_args(["finalize", "--result-id", result_id])
        assert args.command == "finalize"
        assert args.result_id == result_id

    def test_missing_result_id(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["finalize"])
        assert exc_info.value.code != 0


class TestStatus:
    """Test parsing of the status subcommand."""

    def test_required_args(self):
        parser = _build_parser()
        result_id = "0x" + "ee" * 32
        args = parser.parse_args(["status", "--result-id", result_id])
        assert args.command == "status"
        assert args.result_id == result_id

    def test_missing_result_id(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["status"])
        assert exc_info.value.code != 0


class TestIsValid:
    """Test parsing of the is-valid subcommand."""

    def test_required_args(self):
        parser = _build_parser()
        result_id = "0x" + "ff" * 32
        args = parser.parse_args(["is-valid", "--result-id", result_id])
        assert args.command == "is-valid"
        assert args.result_id == result_id

    def test_missing_result_id(self):
        parser = _build_parser()
        with pytest.raises(SystemExit) as exc_info:
            parser.parse_args(["is-valid"])
        assert exc_info.value.code != 0


class TestWatch:
    """Test parsing of the watch subcommand."""

    def test_defaults(self):
        parser = _build_parser()
        args = parser.parse_args(["watch"])
        assert args.command == "watch"
        assert args.from_block == 0
        assert args.interval == 2.0

    def test_custom_from_block(self):
        parser = _build_parser()
        args = parser.parse_args(["watch", "--from-block", "12345"])
        assert args.from_block == 12345

    def test_custom_interval(self):
        parser = _build_parser()
        args = parser.parse_args(["watch", "--interval", "5.0"])
        assert args.interval == 5.0

    def test_all_watch_options(self):
        parser = _build_parser()
        args = parser.parse_args([
            "watch", "--from-block", "100", "--interval", "10"
        ])
        assert args.from_block == 100
        assert args.interval == 10.0


class TestNoCommand:
    """When no command is given, main should print help and exit 0."""

    def test_no_args_exits_zero(self):
        with pytest.raises(SystemExit) as exc_info:
            main([])
        assert exc_info.value.code == 0


class TestRequireGlobals:
    """Test that commands exit 1 when a required global option is missing."""

    def test_submit_result_requires_globals(self):
        """submit-result without --rpc-url should fail."""
        with pytest.raises(SystemExit) as exc_info:
            main([
                "submit-result",
                "--model-hash", "0x" + "aa" * 32,
                "--input-hash", "0x" + "bb" * 32,
                "--result", "0xbeef",
                "--attestation", "0x00",
            ])
        # exit(1) from _require_globals
        assert exc_info.value.code == 1

    def test_status_requires_rpc_url(self):
        with pytest.raises(SystemExit) as exc_info:
            main(["status", "--result-id", "0x" + "ab" * 32])
        assert exc_info.value.code == 1

    def test_status_requires_contract(self):
        with pytest.raises(SystemExit) as exc_info:
            main([
                "--rpc-url", "http://localhost:8545",
                "status", "--result-id", "0x" + "ab" * 32,
            ])
        assert exc_info.value.code == 1

    def test_challenge_requires_private_key(self):
        with pytest.raises(SystemExit) as exc_info:
            main([
                "--rpc-url", "http://localhost:8545",
                "--contract", "0x" + "11" * 20,
                "challenge",
                "--result-id", "0x" + "ab" * 32,
            ])
        assert exc_info.value.code == 1

    def test_finalize_requires_private_key(self):
        with pytest.raises(SystemExit) as exc_info:
            main([
                "--rpc-url", "http://localhost:8545",
                "--contract", "0x" + "11" * 20,
                "finalize",
                "--result-id", "0x" + "ab" * 32,
            ])
        assert exc_info.value.code == 1


class TestMainDispatch:
    """Test which verifier method main() calls for each command, and with what."""

    @pytest.fixture
    def verifier(self):
        """Replace cli._make_verifier with a mock and return the mock verifier."""
        mock_verifier = MagicMock()
        with patch.object(cli, "_make_verifier", return_value=mock_verifier) as make:
            yield mock_verifier
            make.assert_called_once()

    def test_submit_result(self, verifier, capsys):
        verifier.submit_result.return_value = "0x" + "cd" * 32
        _main_without_exit(WRITE_GLOBALS + [
            "submit-result",
            "--model-hash", "0x" + "aa" * 32,
            "--input-hash", "0x" + "bb" * 32,
            "--result", "0xbeef",
            "--attestation", "0x01",
            "--stake", "123",
        ])
        assert verifier.method_calls == [
            mock.call.submit_result(
                model_hash="0x" + "aa" * 32,
                input_hash="0x" + "bb" * 32,
                result="0xbeef",
                attestation="0x01",
                stake_wei=123,
            )
        ]
        assert capsys.readouterr().out == f"Result ID: {'0x' + 'cd' * 32}\n"

    def test_challenge(self, verifier, capsys):
        verifier.challenge.return_value = "0xc1"
        _main_without_exit(WRITE_GLOBALS + [
            "challenge", "--result-id", RESULT_ID, "--bond", "456",
        ])
        assert verifier.method_calls == [mock.call.challenge(result_id=RESULT_ID, bond_wei=456)]
        assert capsys.readouterr().out == "Challenge tx: 0xc1\n"

    def test_finalize(self, verifier, capsys):
        verifier.finalize.return_value = "0xf1"
        _main_without_exit(WRITE_GLOBALS + ["finalize", "--result-id", RESULT_ID])
        assert verifier.method_calls == [mock.call.finalize(result_id=RESULT_ID)]
        assert capsys.readouterr().out == "Finalize tx: 0xf1\n"

    def test_status(self, verifier, capsys):
        verifier.get_result.return_value = _ml_result()
        _main_without_exit(READ_GLOBALS + ["status", "--result-id", RESULT_ID])
        assert verifier.method_calls == [mock.call.get_result(result_id=RESULT_ID)]
        out = capsys.readouterr().out
        assert f"Submitter:          {'0x' + '55' * 20}\n" in out
        assert "Result:             0xbeef\n" in out
        assert "Challenged:         True\n" in out

    def test_is_valid(self, verifier, capsys):
        verifier.is_result_valid.return_value = False
        _main_without_exit(READ_GLOBALS + ["is-valid", "--result-id", RESULT_ID])
        assert verifier.method_calls == [mock.call.is_result_valid(result_id=RESULT_ID)]
        assert capsys.readouterr().out == "false\n"

    def test_watch(self, capsys):
        """watch polls from --from-block, then from the returned next block."""
        watcher = MagicMock()
        watcher.poll_events.side_effect = [([], 15), ([], 16)]
        with patch.object(cli, "_make_watcher", return_value=watcher), \
                patch.object(cli, "_make_verifier") as make_verifier, \
                patch.object(cli.signal, "signal") as mock_signal, \
                patch.object(cli.time, "sleep") as mock_sleep:
            mock_sleep.side_effect = _stop_on_second_sleep(mock_signal)
            _main_without_exit(READ_GLOBALS + [
                "watch", "--from-block", "12", "--interval", "0.5",
            ])
        make_verifier.assert_not_called()
        assert watcher.poll_events.call_args_list == [
            mock.call(from_block=12, to_block="latest"),
            mock.call(from_block=15, to_block="latest"),
        ]
        assert mock_sleep.call_args_list == [mock.call(0.5), mock.call(0.5)]
        assert "Watching events from block 12 (interval=0.5s)" in capsys.readouterr().out


def _stop_on_second_sleep(mock_signal: MagicMock):
    """time.sleep stand-in: on its second call, run the SIGINT handler main() installed."""
    calls = []

    def sleep(_seconds):
        calls.append(_seconds)
        if len(calls) == 2:
            handler = mock_signal.call_args_list[0].args[1]
            handler(None, None)

    return sleep


class TestReadOnlyWithoutPrivateKey:
    """status and is-valid work without --private-key, as the CLI docstring shows.

    The real _make_verifier and TEEVerifier constructor run; only the read
    method is patched, so no RPC call is made.
    """

    def test_is_valid(self, capsys):
        with patch.object(
            TEEVerifier, "is_result_valid", autospec=True, return_value=True
        ) as is_valid:
            _main_without_exit(READ_GLOBALS + ["is-valid", "--result-id", RESULT_ID])
        is_valid.assert_called_once()
        assert is_valid.call_args.kwargs == {"result_id": RESULT_ID}
        assert is_valid.call_args.args[0].account_address is None
        assert capsys.readouterr().out == "true\n"

    def test_status(self, capsys):
        with patch.object(
            TEEVerifier, "get_result", autospec=True, return_value=_ml_result()
        ) as get_result:
            _main_without_exit(READ_GLOBALS + ["status", "--result-id", RESULT_ID])
        get_result.assert_called_once()
        assert get_result.call_args.kwargs == {"result_id": RESULT_ID}
        assert get_result.call_args.args[0].account_address is None
        assert "Finalized:          False\n" in capsys.readouterr().out


class TestCommandNames:
    """Ensure all expected commands are registered."""

    def test_all_subcommands_exist(self):
        parser = _build_parser()
        # Access the subparsers action to list registered commands
        subparsers_actions = [
            action for action in parser._actions
            if isinstance(action, argparse._SubParsersAction)
        ]
        assert len(subparsers_actions) == 1
        choices = set(subparsers_actions[0].choices.keys())
        expected = {"submit-result", "challenge", "finalize", "status", "is-valid", "watch"}
        assert choices == expected
