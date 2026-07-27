#!/bin/bash

# Build script for codec Rust Telegram bot

echo "Building codec Rust Telegram bot..."

# Build in release mode
cargo build --release

if [ $? -eq 0 ]; then
    echo "✅ Build successful!"
    echo "📁 Binary location: ./target/release/codec"
    echo ""
    echo "To run the bot:"
    echo "1. Set your Telegram bot token: keyring set telegram \$(hostname) <your_bot_token>"
    echo "2. (Optional) Set Claude API key: keyring set claude \$(hostname) <your_claude_api_key>"
    echo "3. Set your Telegram user ID (REQUIRED - the bot will not start without it):"
    echo "     export CODEC_TARGET_USER_ID=<your_user_id>"
    echo "4. Run: ./target/release/codec"
else
    echo "❌ Build failed!"
    exit 1
fi