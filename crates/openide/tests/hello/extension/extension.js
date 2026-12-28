const vscode = require("vscode");

exports.activate = (context) => {
  const channel = vscode.window.createOutputChannel("Hello");
  const ping = async () => {
    const count = context.globalState.get("count", 0) + 1;
    await context.globalState.update("count", count);
    const picked = await vscode.window.showInformationMessage("hello from extension", "Yes", "No");
    console.log(`picked=${picked}`);
    channel.appendLine(`picked=${picked}`);
    return count;
  };
  context.subscriptions.push(channel, vscode.commands.registerCommand("hello.ping", ping));
};
