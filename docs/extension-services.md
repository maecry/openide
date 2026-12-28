# Services for extensions

What the extension host of VS Code can call, and what of it OpenIDE answers. Made from `SERVICES` in
`crates/openide/src/ext/services.rs` by the test `the_list_is_current`: do not edit it here.

Where there is nothing to give, such as accounts, the answer is an empty list. To all else the extension gets
`undefined`, and the channel Extension Host of the Output panel says so, but for what is ignored on purpose.

| Service | Answered | Ignored on purpose |
| --- | --- | --- |
| `MainThreadAuthentication` | `$getAccounts` |  |
| `MainThreadBulkEdits` | not yet |  |
| `MainThreadLanguageModels` | `$selectChatModels` |  |
| `MainThreadEmbeddings` | not yet |  |
| `MainThreadChatAgents2` | `$provideCustomAgents`, `$provideInstructions`, `$provideSkills`, `$provideSlashCommands`, `$provideHooks`, `$providePlugins` |  |
| `MainThreadCodeMapper` | not yet |  |
| `MainThreadLanguageModelTools` | `$getTools` |  |
| `MainThreadGitExtension` | not yet |  |
| `MainThreadClipboard` | not yet |  |
| `MainThreadCommands` | all |  |
| `MainThreadComments` | not yet |  |
| `MainThreadConfiguration` | not yet |  |
| `MainThreadConsole` | `$logExtensionHostMessage` |  |
| `MainThreadDebugService` |  | `$registerDebugTypes` |
| `MainThreadDecorations` | not yet |  |
| `MainThreadDiagnostics` | not yet |  |
| `MainThreadDialogs` | not yet |  |
| `MainThreadDocuments` | not yet |  |
| `MainThreadDocumentContentProviders` | not yet |  |
| `MainThreadTextEditors` | not yet |  |
| `MainThreadEditorInsets` | not yet |  |
| `MainThreadEditorTabs` | not yet |  |
| `MainThreadErrors` | `$onUnexpectedError` |  |
| `MainThreadTreeViews` | not yet |  |
| `MainThreadDownloadService` | not yet |  |
| `MainThreadLanguageFeatures` | not yet |  |
| `MainThreadLanguages` | not yet |  |
| `MainThreadLogger` | all |  |
| `MainThreadMessageService` | `$showMessage` |  |
| `MainThreadOutputService` | all |  |
| `MainThreadProgress` | not yet |  |
| `MainThreadQuickDiff` | not yet |  |
| `MainThreadAgentEditorComments` | not yet |  |
| `MainThreadDocumentDiff` | not yet |  |
| `MainThreadQuickOpen` | not yet |  |
| `MainThreadStatusBar` | not yet |  |
| `MainThreadSecretState` | not yet |  |
| `MainThreadStorage` | all |  |
| `MainThreadSpeech` | not yet |  |
| `MainThreadTelemetry` |  | all |
| `MainThreadMeteredConnection` | not yet |  |
| `MainThreadTerminalService` |  | `$registerProcessSupport` |
| `MainThreadTerminalShellIntegration` | not yet |  |
| `MainThreadWebviews` | not yet |  |
| `MainThreadWebviewPanels` | not yet |  |
| `MainThreadWebviewViews` | not yet |  |
| `MainThreadCustomEditors` | not yet |  |
| `MainThreadUrls` | `$createAppUri` |  |
| `MainThreadUriOpeners` | not yet |  |
| `MainThreadProfileContentHandlers` | not yet |  |
| `MainThreadWorkspace` | not yet |  |
| `MainThreadFileSystem` |  | `$ensureActivation` |
| `MainThreadFileSystemEventService` | not yet |  |
| `MainThreadExtensionService` | `$getExtension`, `$asBrowserUri`, `$onWillActivateExtension`, `$onDidActivateExtension`, `$onExtensionActivationError`, `$onExtensionRuntimeError` | `$setPerformanceMarks` |
| `MainThreadSCM` | not yet |  |
| `MainThreadSearch` |  | `$registerTextSearchProvider` |
| `MainThreadShare` | not yet |  |
| `MainThreadTask` |  | `$registerSupportedExecutions`, `$registerTaskSystem` |
| `MainThreadWindow` | `$getInitialState`, `$asExternalUri` |  |
| `MainThreadPower` | not yet |  |
| `MainThreadGitHub` | not yet |  |
| `MainThreadLabelService` | not yet |  |
| `MainThreadNotebook` | not yet |  |
| `MainThreadNotebookDocuments` | not yet |  |
| `MainThreadNotebookEditors` | not yet |  |
| `MainThreadNotebookKernels` | not yet |  |
| `MainThreadNotebookRenderers` | not yet |  |
| `MainThreadInteractive` | not yet |  |
| `MainThreadTheming` | not yet |  |
| `MainThreadTunnelService` | not yet |  |
| `MainThreadManagedSockets` | not yet |  |
| `MainThreadBrowserTunnelProxy` | not yet |  |
| `MainThreadTimeline` | not yet |  |
| `MainThreadChatArtifactIntegrations` | not yet |  |
| `MainThreadTesting` | not yet |  |
| `MainThreadLocalization` | all |  |
| `MainThreadMcp` | not yet |  |
| `MainThreadAiRelatedInformation` | not yet |  |
| `MainThreadAiEmbeddingVector` | not yet |  |
| `MainThreadChatStatus` | not yet |  |
| `MainThreadChatQuota` | not yet |  |
| `MainThreadChatInputNotification` | not yet |  |
| `MainThreadAiSettingsSearch` | not yet |  |
| `MainThreadDataChannels` | not yet |  |
| `MainThreadChatSessions` | not yet |  |
| `MainThreadChatOutputRenderer` | not yet |  |
| `MainThreadChatContext` | not yet |  |
| `MainThreadChatDebug` | not yet |  |
| `MainThreadBrowsers` | not yet |  |
| `MainThreadRemoteAgentHosts` | not yet |  |
